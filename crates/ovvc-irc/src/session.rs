//! One IRC connection over the shared `RemoteClient`.
//!
//! Every command that mutates state goes through `ovvc-remote`, which makes the
//! daemon sign it as the attached author. JOIN/PART only change this session's
//! subscription set; they never write a membership event.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ovvc_core::{
    AuthorId, ChannelId, EventId, EventKind, GuildId, SignedEvent, TimelineEntry, timeline,
};
use ovvc_remote::ClientEvent;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf,
};

use crate::codec::{self, Message};
use crate::gateway::{Gateway, sanitize_nick};
use crate::rate::Window;

/// A plaintext or TLS connection, type-erased so the session logic is shared.
pub trait Connection: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Connection for T {}
pub type BoxedStream = Box<dyn Connection>;
type SessionRead = ReadHalf<BoxedStream>;
type SessionWrite = WriteHalf<BoxedStream>;

const SERVER: &str = "ovvc.local";
const MAX_SEEN: usize = 8192;
const MAX_SASL_BYTES: usize = 4096;

#[derive(Debug, Clone)]
struct ChannelRef {
    guild_id: GuildId,
    channel_id: ChannelId,
    name: String,
}

#[derive(Debug, Clone)]
struct Joined {
    guild_id: GuildId,
    channel_id: ChannelId,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaslState {
    Idle,
    AwaitingPlain,
    Payload,
    Done,
}

pub struct Session {
    gateway: Arc<Gateway>,
    id: u64,
    nick: Option<String>,
    user: Option<String>,
    realname: String,
    registered: bool,
    cap_negotiating: bool,
    cap_version: u16,
    caps: HashSet<String>,
    sasl: SaslState,
    sasl_buffer: String,
    sasl_done: bool,
    auth_required: bool,
    token: Option<String>,
    auth_prompted: bool,
    limit_privmsg: Window,
    limit_tagmsg: Window,
    limit_join: Window,
    joined: HashMap<(GuildId, ChannelId), Joined>,
    nicks: HashMap<GuildId, HashMap<AuthorId, String>>,
    reverse_nicks: HashMap<GuildId, HashMap<String, AuthorId>>,
    seen: HashSet<EventId>,
    batch_counter: u64,
    typing_notice_sent: bool,
}

impl Session {
    pub fn new(gateway: Arc<Gateway>, id: u64) -> Self {
        let config = &gateway.config;
        Self {
            auth_required: !gateway.tokens.is_empty(),
            nicks: gateway.nicks.clone(),
            reverse_nicks: gateway.reverse_nicks.clone(),
            limit_privmsg: Window::new(config.privmsg_per_minute),
            limit_tagmsg: Window::new(config.tagmsg_per_minute),
            limit_join: Window::new(config.join_per_minute),
            gateway,
            id,
            nick: None,
            user: None,
            realname: String::new(),
            registered: false,
            cap_negotiating: false,
            cap_version: 0,
            caps: HashSet::new(),
            sasl: SaslState::Idle,
            sasl_buffer: String::new(),
            sasl_done: false,
            token: None,
            auth_prompted: false,
            joined: HashMap::new(),
            seen: HashSet::new(),
            batch_counter: 0,
            typing_notice_sent: false,
        }
    }

    pub async fn run(mut self, stream: BoxedStream) -> Result<()> {
        let (read_half, mut write) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut events = self.gateway.client.subscribe();
        let result = self.run_loop(&mut reader, &mut write, &mut events).await;
        self.release();
        result
    }

    async fn run_loop(
        &mut self,
        reader: &mut BufReader<SessionRead>,
        write: &mut SessionWrite,
        events: &mut tokio::sync::broadcast::Receiver<ClientEvent>,
    ) -> Result<()> {
        self.send_line(
            write,
            &format!(
                ":{SERVER} NOTICE * :*** ovvc IRC gateway. {}",
                if self.auth_required {
                    "SASL PLAIN is required before registration."
                } else {
                    "Loopback access; SASL is not configured."
                }
            ),
        )
        .await?;

        let mut buffer = Vec::new();
        loop {
            tokio::select! {
                read = reader.read_until(b'\n', &mut buffer) => {
                    let count = read?;
                    if count == 0 {
                        break;
                    }
                    if buffer.len() > codec::MAX_LINE_BYTES + 2 {
                        self.send_error(write, "Input line too long").await?;
                        break;
                    }
                    let line = String::from_utf8_lossy(&buffer).into_owned();
                    buffer.clear();
                    let message = match Message::parse(&line) {
                        Ok(message) => message,
                        Err(error) => {
                            self.send_line(
                                write,
                                &format!(":{SERVER} NOTICE * :Malformed IRC line: {error}"),
                            )
                            .await?;
                            continue;
                        }
                    };
                    if !self.handle(&message, write).await? {
                        break;
                    }
                }
                event = events.recv() => {
                    match event {
                        Ok(event) => self.on_client_event(event, write).await?,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle(&mut self, message: &Message, write: &mut SessionWrite) -> Result<bool> {
        match message.command.as_str() {
            "CAP" => self.handle_cap(message, write).await?,
            "AUTHENTICATE" => self.handle_authenticate(message, write).await?,
            "NICK" => self.handle_nick(message, write).await?,
            "USER" => self.handle_user(message, write).await?,
            "PASS" => {
                self.send_line(
                    write,
                    &format!(":{SERVER} NOTICE * :PASS is not used; authenticate with SASL"),
                )
                .await?;
            }
            "PING" => {
                let token = message.params.first().map(String::as_str).unwrap_or("");
                self.send_line(write, &format!(":{SERVER} PONG {SERVER} :{token}"))
                    .await?;
            }
            "PONG" => {}
            "QUIT" => {
                self.send_error(write, "Client quit").await?;
                return Ok(false);
            }
            _ if !self.registered => {
                self.send_numeric(write, "451", &["*"], "You have not registered")
                    .await?;
            }
            "JOIN" => self.handle_join(message, write).await?,
            "PART" => self.handle_part(message, write).await?,
            "PRIVMSG" => self.handle_privmsg(message, write).await?,
            "TAGMSG" => self.handle_tagmsg(message, write).await?,
            "CHATHISTORY" => self.handle_chathistory(message, write).await?,
            "NAMES" => self.handle_names(message, write).await?,
            "MODE" => self.handle_mode(message, write).await?,
            "TOPIC" => self.handle_topic(message, write).await?,
            "WHO" => self.handle_who(message, write).await?,
            "WHOIS" => self.handle_whois(message, write).await?,
            "LIST" => self.handle_list(write).await?,
            "AWAY" => {
                self.send_numeric(write, "305", &[], "You are no longer marked as being away")
                    .await?;
            }
            "ISON" => {
                let online: Vec<String> = message
                    .params
                    .iter()
                    .filter(|want| self.nick_known(want))
                    .cloned()
                    .collect();
                self.send_numeric(write, "303", &[], &online.join(" "))
                    .await?;
            }
            other => {
                self.send_numeric(write, "421", &[other], "Unknown command")
                    .await?;
            }
        }
        Ok(true)
    }

    async fn send_line(&self, write: &mut SessionWrite, line: &str) -> Result<()> {
        write.write_all(line.as_bytes()).await?;
        write.write_all(b"\r\n").await?;
        write.flush().await?;
        Ok(())
    }

    async fn send_message(&self, write: &mut SessionWrite, message: &Message) -> Result<()> {
        let line = message.encode()?;
        self.send_line(write, &line).await
    }

    async fn send_error(&self, write: &mut SessionWrite, text: &str) -> Result<()> {
        self.send_line(write, &format!("ERROR :{text}")).await
    }

    fn numeric(&self, code: &str, params: &[&str], trailing: &str) -> Message {
        let mut message = Message::new(code);
        message.prefix = Some(SERVER.to_string());
        message
            .params
            .push(self.nick.clone().unwrap_or_else(|| "*".to_string()));
        for param in params {
            message.params.push((*param).to_string());
        }
        if !trailing.is_empty() {
            message.params.push(trailing.to_string());
        }
        message
    }

    async fn send_numeric(
        &self,
        write: &mut SessionWrite,
        code: &str,
        params: &[&str],
        trailing: &str,
    ) -> Result<()> {
        self.send_message(write, &self.numeric(code, params, trailing))
            .await
    }

    async fn send_notice(&self, write: &mut SessionWrite, target: &str, text: &str) -> Result<()> {
        let mut message = Message::new("NOTICE");
        message.prefix = Some(SERVER.to_string());
        message.params = vec![target.to_string(), text.to_string()];
        self.send_message(write, &message).await
    }

    fn supported_caps(&self) -> Vec<String> {
        let mut caps = vec![
            "message-tags".to_string(),
            "server-time".to_string(),
            "batch".to_string(),
            "draft/chathistory".to_string(),
            "draft/reply".to_string(),
            "draft/react".to_string(),
        ];
        if self.auth_required {
            caps.push("sasl=PLAIN".to_string());
        }
        caps
    }

    async fn handle_cap(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let supported = self.supported_caps();
        match negotiate_cap(
            &mut self.cap_negotiating,
            &mut self.cap_version,
            &mut self.caps,
            &supported,
            message,
        ) {
            CapOutcome::Line(line) => self.send_line(write, &line).await?,
            CapOutcome::Invalid(subcommand) => {
                self.send_numeric(write, "410", &[&subcommand], "Invalid CAP command")
                    .await?;
            }
            CapOutcome::End => {
                self.try_register(write).await?;
            }
            CapOutcome::Ignore => {}
        }
        Ok(())
    }

    async fn handle_authenticate(
        &mut self,
        message: &Message,
        write: &mut SessionWrite,
    ) -> Result<()> {
        if self.sasl == SaslState::Done {
            self.send_numeric(write, "907", &[], "You have already authenticated")
                .await?;
            return Ok(());
        }
        if !self.auth_required {
            self.send_numeric(write, "904", &[], "SASL is not configured on this listener")
                .await?;
            return Ok(());
        }
        let argument = message.params.first().map(String::as_str).unwrap_or("");
        if argument == "*" {
            self.sasl = SaslState::Idle;
            self.sasl_buffer.clear();
            self.send_numeric(write, "906", &[], "SASL authentication aborted")
                .await?;
            return Ok(());
        }
        if argument.eq_ignore_ascii_case("PLAIN") {
            self.sasl = SaslState::AwaitingPlain;
            self.sasl_buffer.clear();
            self.send_line(write, "AUTHENTICATE +").await?;
            return Ok(());
        }
        if self.sasl != SaslState::AwaitingPlain && self.sasl != SaslState::Payload {
            self.send_numeric(
                write,
                "904",
                &[],
                "Send AUTHENTICATE PLAIN before the payload",
            )
            .await?;
            return Ok(());
        }
        self.sasl = SaslState::Payload;
        if argument == "+" {
            self.finish_sasl(write).await?;
            return Ok(());
        }
        self.sasl_buffer.push_str(argument);
        if self.sasl_buffer.len() > MAX_SASL_BYTES {
            self.sasl_buffer.clear();
            self.sasl = SaslState::Idle;
            self.send_numeric(write, "905", &[], "SASL message too long")
                .await?;
            return Ok(());
        }
        // The last chunk is shorter than 400 bytes, so the client will not
        // send the extra `+` terminator. A full chunk waits for it.
        if argument.len() < 400 {
            self.finish_sasl(write).await?;
        }
        Ok(())
    }

    async fn finish_sasl(&mut self, write: &mut SessionWrite) -> Result<()> {
        let payload = std::mem::take(&mut self.sasl_buffer);
        self.sasl = SaslState::Idle;
        let decoded = match BASE64.decode(payload.as_bytes()) {
            Ok(bytes) => bytes,
            Err(_) => {
                self.send_numeric(write, "904", &[], "SASL authentication failed")
                    .await?;
                return Ok(());
            }
        };
        let parts: Vec<&[u8]> = decoded.split(|byte| *byte == 0).collect();
        if parts.len() < 3 {
            self.send_numeric(write, "904", &[], "SASL authentication failed")
                .await?;
            return Ok(());
        }
        let authcid = String::from_utf8_lossy(parts[1]).to_string();
        let password = String::from_utf8_lossy(parts[2]).to_string();
        let Some(label) = self.gateway.tokens.verify(&password) else {
            self.send_numeric(write, "904", &[], "SASL authentication failed")
                .await?;
            return Ok(());
        };
        let label = label.to_string();
        if !self.gateway.token_limits.begin_session(&password) {
            self.send_numeric(
                write,
                "904",
                &[],
                "Too many concurrent sessions for this token",
            )
            .await?;
            return Ok(());
        }
        self.token = Some(password);
        self.sasl = SaslState::Done;
        self.sasl_done = true;

        let nick = self.nick.clone().unwrap_or_else(|| "*".to_string());
        let account = if authcid.trim().is_empty() {
            label.clone()
        } else {
            authcid.trim().to_string()
        };
        self.send_numeric(
            write,
            "900",
            &[&format!("{nick}!u@{SERVER}"), &account],
            &format!("You are now logged in as {label}"),
        )
        .await?;
        self.send_numeric(write, "903", &[], "SASL authentication successful")
            .await?;
        self.try_register(write).await?;
        Ok(())
    }

    async fn handle_nick(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(raw) = message.params.first() else {
            self.send_numeric(write, "431", &[], "No nickname given")
                .await?;
            return Ok(());
        };
        let nick = sanitize_nick(raw);
        if nick.is_empty() || nick.len() > 30 {
            self.send_numeric(write, "432", &[raw], "Erroneous nickname")
                .await?;
            return Ok(());
        }
        if !self.registered {
            self.nick = Some(nick);
            self.try_register(write).await?;
            return Ok(());
        }
        if self.nick.as_deref() == Some(nick.as_str()) {
            return Ok(());
        }

        let old = self.nick.clone().unwrap_or_default();
        let new = self.gateway.nick_registry.claim(&nick, self.id);
        self.gateway.nick_registry.release(&old, self.id);
        self.nick = Some(new.clone());
        let prefix = format!("{old}!u@{SERVER}");
        self.send_line(write, &format!(":{prefix} NICK :{new}"))
            .await?;

        // A NICK is the authenticated author renaming itself, never another
        // person. Every joined guild receives the same signed MemberRenamed.
        let mut guilds: Vec<GuildId> = self.joined.values().map(|joined| joined.guild_id).collect();
        guilds.sort();
        guilds.dedup();
        for guild_id in guilds {
            if let Err(error) = self.gateway.client.set_display_name(guild_id, &new) {
                self.send_notice(
                    write,
                    &new,
                    &format!("Could not rename in this guild: {error}"),
                )
                .await?;
            }
            self.set_member_nick(guild_id, self.gateway.author, &new);
        }
        Ok(())
    }

    async fn handle_user(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        if self.registered {
            self.send_numeric(write, "462", &[], "You may not reregister")
                .await?;
            return Ok(());
        }
        let user = message
            .params
            .first()
            .map(|value| sanitize_user(value))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "u".to_string());
        self.user = Some(user);
        self.realname = message
            .params
            .last()
            .cloned()
            .unwrap_or_default()
            .trim_matches(':')
            .to_string();
        if self.auth_required && !self.sasl_done {
            if !self.auth_prompted {
                self.auth_prompted = true;
                self.send_numeric(
                    write,
                    "464",
                    &[],
                    "SASL authentication is required before registration",
                )
                .await?;
            }
            return Ok(());
        }
        self.try_register(write).await
    }

    async fn try_register(&mut self, write: &mut SessionWrite) -> Result<()> {
        if self.registered || self.cap_negotiating {
            return Ok(());
        }
        let Some(requested) = self.nick.clone() else {
            return Ok(());
        };
        let Some(_user) = self.user.clone() else {
            return Ok(());
        };
        if self.auth_required && !self.sasl_done {
            return Ok(());
        }
        let nick = self.gateway.nick_registry.claim(&requested, self.id);
        self.nick = Some(nick.clone());
        self.registered = true;

        self.send_numeric(write, "001", &[], &format!("Welcome to ovvc, {nick}"))
            .await?;
        self.send_numeric(
            write,
            "002",
            &[],
            &format!("Your host is {SERVER}, running ovvc-irc"),
        )
        .await?;
        self.send_numeric(
            write,
            "003",
            &[],
            "This server is a gateway to the local ovvc daemon",
        )
        .await?;
        self.send_numeric(
            write,
            "004",
            &[SERVER, "ovvc-irc", "0.1"],
            "ovvc IRC gateway",
        )
        .await?;
        self.send_numeric(
            write,
            "005",
            &[
                "CHANTYPES=#",
                "CASEMAPPING=ascii",
                &format!("NETWORK={}", self.gateway.config.network_name),
            ],
            "are supported by this server",
        )
        .await?;
        self.send_numeric(
            write,
            "375",
            &[],
            &format!("- {SERVER} Message of the day -"),
        )
        .await?;
        let motd: Vec<String> = if self.gateway.config.motd.is_empty() {
            vec![
                "This gateway signs every message as the attached ovvc author.".to_string(),
                "It does not own identity and does not keep a second copy of history.".to_string(),
            ]
        } else {
            self.gateway.config.motd.clone()
        };
        for line in motd {
            self.send_numeric(write, "372", &[], &format!("- {line}"))
                .await?;
        }
        self.send_numeric(write, "376", &[], "End of /MOTD command")
            .await?;

        if nick != requested {
            let prefix = format!("{requested}!u@{SERVER}");
            self.send_line(write, &format!(":{prefix} NICK :{nick}"))
                .await?;
        }
        Ok(())
    }

    async fn handle_join(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(targets) = message.params.first() else {
            self.send_numeric(write, "461", &["JOIN"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        if targets == "0" {
            let joined: Vec<ChannelRef> = self
                .joined
                .values()
                .map(|joined| ChannelRef {
                    guild_id: joined.guild_id,
                    channel_id: joined.channel_id,
                    name: joined.name.clone(),
                })
                .collect();
            for channel in joined {
                self.part_channel(&channel, "Leaving all channels", write)
                    .await?;
            }
            return Ok(());
        }
        for target in targets.split(',') {
            let target = target.trim();
            if target.is_empty() {
                continue;
            }
            let Some(channel) = self.exposed(target) else {
                self.send_numeric(write, "403", &[target], "No such channel")
                    .await?;
                continue;
            };
            let key = (channel.guild_id, channel.channel_id);
            if self.joined.contains_key(&key) {
                continue;
            }
            if !self.allow_join() {
                self.send_numeric(write, "439", &[&channel.name], "Too many JOINs; slow down")
                    .await?;
                continue;
            }
            self.joined.insert(
                key,
                Joined {
                    guild_id: channel.guild_id,
                    channel_id: channel.channel_id,
                    name: channel.name.clone(),
                },
            );
            let prefix = self.self_prefix();
            self.send_line(write, &format!(":{prefix} JOIN {}", channel.name))
                .await?;
            self.send_numeric(write, "331", &[&channel.name], "No topic is set")
                .await?;
            self.send_names(&channel, write).await?;
            self.send_join_history(&channel, write).await?;
        }
        Ok(())
    }

    async fn handle_part(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(targets) = message.params.first() else {
            self.send_numeric(write, "461", &["PART"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        let reason = message
            .params
            .get(1)
            .cloned()
            .unwrap_or_else(|| "Leaving".to_string());
        for target in targets.split(',') {
            let Some(channel) = self.joined_target(target) else {
                self.send_numeric(write, "442", &[target], "You are not on that channel")
                    .await?;
                continue;
            };
            self.part_channel(&channel, &reason, write).await?;
        }
        Ok(())
    }

    async fn part_channel(
        &mut self,
        channel: &ChannelRef,
        reason: &str,
        write: &mut SessionWrite,
    ) -> Result<()> {
        self.joined.remove(&(channel.guild_id, channel.channel_id));
        let prefix = self.self_prefix();
        self.send_line(write, &format!(":{prefix} PART {} :{reason}", channel.name))
            .await
    }

    async fn handle_names(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        if let Some(target) = message.params.first() {
            if let Some(channel) = self.exposed(target) {
                self.send_names(&channel, write).await?;
            } else {
                self.send_numeric(write, "403", &[target], "No such channel")
                    .await?;
            }
            return Ok(());
        }
        let joined: Vec<ChannelRef> = self
            .joined
            .values()
            .map(|joined| ChannelRef {
                guild_id: joined.guild_id,
                channel_id: joined.channel_id,
                name: joined.name.clone(),
            })
            .collect();
        for channel in joined {
            self.send_names(&channel, write).await?;
        }
        Ok(())
    }

    async fn send_names(&mut self, channel: &ChannelRef, write: &mut SessionWrite) -> Result<()> {
        let members = self.gateway.client.list_members(channel.guild_id)?;
        let mut names: Vec<String> = members
            .iter()
            .map(|member| self.display_nick(channel.guild_id, member.author))
            .collect();
        names.sort();
        let names = names.join(" ");
        self.send_numeric(write, "353", &["=", &channel.name], &names)
            .await?;
        self.send_numeric(write, "366", &[&channel.name], "End of /NAMES list")
            .await
    }

    async fn send_join_history(
        &mut self,
        channel: &ChannelRef,
        write: &mut SessionWrite,
    ) -> Result<()> {
        let limit = self.gateway.config.history_limit;
        match self
            .gateway
            .client
            .history_before(channel.guild_id, channel.channel_id, None, limit)
        {
            Ok(page) => {
                self.send_history_events(channel, page.events, write, true, None)
                    .await
            }
            Err(error) => {
                self.send_notice(
                    write,
                    &channel.name,
                    &format!("Could not load history: {error}"),
                )
                .await
            }
        }
    }

    async fn handle_privmsg(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(target) = message.params.first() else {
            self.send_numeric(write, "461", &["PRIVMSG"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        let Some(channel) = self.joined_target(target) else {
            self.send_numeric(write, "404", &[target], "Cannot send to channel")
                .await?;
            return Ok(());
        };
        if !self.allow_privmsg() {
            self.send_numeric(
                write,
                "439",
                &[&channel.name],
                "Too many messages; slow down",
            )
            .await?;
            return Ok(());
        }
        let text = message.params.get(1).cloned().unwrap_or_default();

        if let Some(target_id) = message.tag("+draft/edit") {
            let Some(event_id) = parse_event_id(target_id) else {
                self.send_notice(write, &channel.name, "Malformed +draft/edit target")
                    .await?;
                return Ok(());
            };
            if !self.owns_event(&channel, event_id)? {
                self.send_notice(
                    write,
                    &channel.name,
                    "You may only edit messages you authored",
                )
                .await?;
                return Ok(());
            }
            match self
                .gateway
                .client
                .edit_message(channel.guild_id, event_id, &text)
            {
                Ok(_) => {}
                Err(error) => {
                    self.send_notice(write, &channel.name, &format!("Edit failed: {error}"))
                        .await?;
                }
            }
            return Ok(());
        }

        if let Some(target_id) = message.tag("+draft/delete") {
            let Some(event_id) = parse_event_id(target_id) else {
                self.send_notice(write, &channel.name, "Malformed +draft/delete target")
                    .await?;
                return Ok(());
            };
            if !self.owns_event(&channel, event_id)? {
                self.send_notice(
                    write,
                    &channel.name,
                    "You may only delete messages you authored",
                )
                .await?;
                return Ok(());
            }
            if let Err(error) = self
                .gateway
                .client
                .delete_message(channel.guild_id, event_id)
            {
                self.send_notice(write, &channel.name, &format!("Delete failed: {error}"))
                    .await?;
            }
            return Ok(());
        }

        if text.is_empty() {
            self.send_numeric(write, "412", &[], "No text to send")
                .await?;
            return Ok(());
        }
        let body = strip_ctcp_action(&text);
        let reply_to = message.tag("+draft/reply").and_then(parse_event_id);
        match self.gateway.client.post_message_full(
            channel.guild_id,
            channel.channel_id,
            &body,
            reply_to,
            &[],
        ) {
            Ok(_) => {}
            Err(error) => {
                self.send_notice(write, &channel.name, &format!("Send failed: {error}"))
                    .await?;
            }
        }
        Ok(())
    }

    async fn handle_tagmsg(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(target) = message.params.first() else {
            self.send_numeric(write, "461", &["TAGMSG"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        let Some(channel) = self.joined_target(target) else {
            self.send_numeric(write, "404", &[target], "Cannot send to channel")
                .await?;
            return Ok(());
        };
        if message.has_tag("+typing") {
            // `ovvc-remote` has no typing setter yet; the daemon exposes
            // SetTyping over IPC but the frontend crate does not. Say so
            // instead of pretending the marker was sent.
            if !self.typing_notice_sent {
                self.typing_notice_sent = true;
                self.send_notice(
                    write,
                    &channel.name,
                    "Typing notifications are not exposed by ovvc-remote in this build",
                )
                .await?;
            }
            return Ok(());
        }

        if !self.allow_tagmsg() {
            self.send_numeric(
                write,
                "439",
                &[&channel.name],
                "Too many TAGMSG lines; slow down",
            )
            .await?;
            return Ok(());
        }

        if let Some(emoji) = message.tag("+draft/react") {
            self.react(&channel, message, emoji, true, write).await?;
            return Ok(());
        }
        if let Some(emoji) = message.tag("+draft/unreact") {
            self.react(&channel, message, emoji, false, write).await?;
            return Ok(());
        }
        if let Some(target_id) = message.tag("+draft/delete") {
            let Some(event_id) = parse_event_id(target_id) else {
                self.send_notice(write, &channel.name, "Malformed +draft/delete target")
                    .await?;
                return Ok(());
            };
            if !self.owns_event(&channel, event_id)? {
                self.send_notice(
                    write,
                    &channel.name,
                    "You may only delete messages you authored",
                )
                .await?;
                return Ok(());
            }
            if let Err(error) = self
                .gateway
                .client
                .delete_message(channel.guild_id, event_id)
            {
                self.send_notice(write, &channel.name, &format!("Delete failed: {error}"))
                    .await?;
            }
            return Ok(());
        }
        Ok(())
    }

    async fn react(
        &mut self,
        channel: &ChannelRef,
        message: &Message,
        emoji: &str,
        add: bool,
        write: &mut SessionWrite,
    ) -> Result<()> {
        let Some(target_id) = message
            .tag("+draft/reply")
            .or_else(|| message.tag("+draft/react-msgid"))
            .and_then(parse_event_id)
        else {
            self.send_notice(
                write,
                &channel.name,
                "A reaction needs +draft/reply=<msgid>",
            )
            .await?;
            return Ok(());
        };
        if emoji.trim().is_empty() {
            self.send_notice(write, &channel.name, "An empty reaction is not valid")
                .await?;
            return Ok(());
        }
        let result = if add {
            self.gateway
                .client
                .add_reaction(channel.guild_id, target_id, emoji)
        } else {
            self.gateway
                .client
                .remove_reaction(channel.guild_id, target_id, emoji)
        };
        if let Err(error) = result {
            self.send_notice(write, &channel.name, &format!("Reaction failed: {error}"))
                .await?;
        }
        Ok(())
    }

    async fn handle_chathistory(
        &mut self,
        message: &Message,
        write: &mut SessionWrite,
    ) -> Result<()> {
        let Some(subcommand) = message
            .params
            .first()
            .map(|value| value.to_ascii_uppercase())
        else {
            self.send_numeric(write, "461", &["CHATHISTORY"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        let Some(target) = message.params.get(1) else {
            self.send_fail(write, "NEED_MORE_PARAMS", "*", "Missing target")
                .await?;
            return Ok(());
        };
        let Some(channel) = self.joined_target(target) else {
            self.send_fail(
                write,
                "INVALID_TARGET",
                target,
                "You are not on that channel",
            )
            .await?;
            return Ok(());
        };
        let limit = message
            .params
            .iter()
            .rev()
            .find_map(|value| value.parse::<usize>().ok())
            .unwrap_or(self.gateway.config.history_limit)
            .clamp(1, self.gateway.config.history_limit);

        match subcommand.as_str() {
            "LATEST" => {
                match self.gateway.client.history_before(
                    channel.guild_id,
                    channel.channel_id,
                    None,
                    limit,
                ) {
                    Ok(page) => {
                        self.send_chathistory_batch(&channel, page.events, write)
                            .await?
                    }
                    Err(error) => {
                        self.send_fail(
                            write,
                            "MESSAGE_ERROR",
                            &channel.name,
                            &format!("history failed: {error}"),
                        )
                        .await?;
                    }
                }
            }
            "AFTER" => {
                let Some(reference) = message.params.get(2).and_then(|value| msgref_id(value))
                else {
                    self.send_fail(
                        write,
                        "INVALID_PARAMS",
                        &channel.name,
                        "AFTER needs a msgid= reference",
                    )
                    .await?;
                    return Ok(());
                };
                let scan = self.gateway.config.history_scan_limit;
                match self
                    .gateway
                    .client
                    .history(channel.guild_id, channel.channel_id, scan)
                {
                    Ok(events) => {
                        let Some(position) = events
                            .iter()
                            .position(|event| event.id().ok().as_ref() == Some(&reference))
                        else {
                            self.send_fail(
                                write,
                                "INVALID_PARAMS",
                                &channel.name,
                                "The msgid is outside the bounded history scan",
                            )
                            .await?;
                            return Ok(());
                        };
                        let selected: Vec<SignedEvent> =
                            events[position + 1..].iter().take(limit).cloned().collect();
                        self.send_chathistory_batch(&channel, selected, write)
                            .await?;
                    }
                    Err(error) => {
                        self.send_fail(
                            write,
                            "MESSAGE_ERROR",
                            &channel.name,
                            &format!("history failed: {error}"),
                        )
                        .await?;
                    }
                }
            }
            "BETWEEN" => {
                let Some(first) = message.params.get(2).and_then(|value| msgref_id(value)) else {
                    self.send_fail(
                        write,
                        "INVALID_PARAMS",
                        &channel.name,
                        "BETWEEN needs two msgid= references",
                    )
                    .await?;
                    return Ok(());
                };
                let Some(second) = message.params.get(3).and_then(|value| msgref_id(value)) else {
                    self.send_fail(
                        write,
                        "INVALID_PARAMS",
                        &channel.name,
                        "BETWEEN needs two msgid= references",
                    )
                    .await?;
                    return Ok(());
                };
                let scan = self.gateway.config.history_scan_limit;
                match self
                    .gateway
                    .client
                    .history(channel.guild_id, channel.channel_id, scan)
                {
                    Ok(events) => {
                        let first_pos = events
                            .iter()
                            .position(|event| event.id().ok().as_ref() == Some(&first));
                        let second_pos = events
                            .iter()
                            .position(|event| event.id().ok().as_ref() == Some(&second));
                        let (Some(first_pos), Some(second_pos)) = (first_pos, second_pos) else {
                            self.send_fail(
                                write,
                                "INVALID_PARAMS",
                                &channel.name,
                                "A msgid is outside the bounded history scan",
                            )
                            .await?;
                            return Ok(());
                        };
                        let (start, end) = if first_pos <= second_pos {
                            (first_pos, second_pos)
                        } else {
                            (second_pos, first_pos)
                        };
                        let selected: Vec<SignedEvent> =
                            events[start + 1..end].iter().take(limit).cloned().collect();
                        self.send_chathistory_batch(&channel, selected, write)
                            .await?;
                    }
                    Err(error) => {
                        self.send_fail(
                            write,
                            "MESSAGE_ERROR",
                            &channel.name,
                            &format!("history failed: {error}"),
                        )
                        .await?;
                    }
                }
            }
            _ => {
                self.send_fail(
                    write,
                    "UNKNOWN_COMMAND",
                    &channel.name,
                    "Only LATEST, AFTER and BETWEEN are implemented",
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn send_fail(
        &self,
        write: &mut SessionWrite,
        code: &str,
        context: &str,
        description: &str,
    ) -> Result<()> {
        let mut message = Message::new("FAIL");
        message.prefix = Some(SERVER.to_string());
        message.params = vec![
            "CHATHISTORY".to_string(),
            code.to_string(),
            context.to_string(),
            description.to_string(),
        ];
        self.send_message(write, &message).await
    }

    async fn send_chathistory_batch(
        &mut self,
        channel: &ChannelRef,
        events: Vec<SignedEvent>,
        write: &mut SessionWrite,
    ) -> Result<()> {
        self.batch_counter = self.batch_counter.wrapping_add(1);
        let batch_id = format!("ovvc{}", self.batch_counter);
        let use_batch = self.caps.contains("batch");
        if use_batch {
            let mut batch = Message::new("BATCH");
            batch.prefix = Some(SERVER.to_string());
            batch.params = vec![
                format!("+{batch_id}"),
                "chathistory".to_string(),
                channel.name.clone(),
            ];
            self.send_message(write, &batch).await?;
        }
        self.send_history_events(
            channel,
            events,
            write,
            false,
            if use_batch { Some(&batch_id) } else { None },
        )
        .await?;
        if use_batch {
            let mut batch = Message::new("BATCH");
            batch.prefix = Some(SERVER.to_string());
            batch.params = vec![format!("-{batch_id}")];
            self.send_message(write, &batch).await?;
        }
        Ok(())
    }

    async fn send_history_events(
        &mut self,
        channel: &ChannelRef,
        events: Vec<SignedEvent>,
        write: &mut SessionWrite,
        respect_seen: bool,
        batch: Option<&str>,
    ) -> Result<()> {
        let mut page_seen: HashSet<EventId> = HashSet::new();
        let entries = match timeline(&events) {
            Ok(entries) => entries,
            Err(error) => {
                // A fold failure must not hide the log. Emit the raw message
                // bodies; edits and tombstones are simply not applied.
                eprintln!("ovvc-irc: timeline fold failed: {error}");
                for event in &events {
                    let Some((body, reply)) = message_parts(&event.body.kind) else {
                        continue;
                    };
                    let Ok(id) = event.id() else { continue };
                    if !page_seen.insert(id) {
                        continue;
                    }
                    if respect_seen && !self.seen.insert(id) {
                        continue;
                    }
                    self.seen.insert(id);
                    self.send_message_event(
                        channel,
                        event.body.author,
                        id,
                        body,
                        reply,
                        event.body.timestamp,
                        batch,
                        write,
                    )
                    .await?;
                }
                return Ok(());
            }
        };
        for entry in entries {
            let TimelineEntry::Message {
                event,
                body,
                reply_to,
                ..
            } = entry
            else {
                continue;
            };
            let Ok(id) = event.id() else { continue };
            if !page_seen.insert(id) {
                continue;
            }
            if respect_seen && !self.seen.insert(id) {
                continue;
            }
            self.seen.insert(id);
            let reply = reply_to.and_then(|reference| reference.event.id().ok());
            self.send_message_event(
                channel,
                event.body.author,
                id,
                &body,
                reply,
                event.body.timestamp,
                batch,
                write,
            )
            .await?;
        }
        self.trim_seen();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_message_event(
        &mut self,
        channel: &ChannelRef,
        author: AuthorId,
        id: EventId,
        body: &str,
        reply: Option<EventId>,
        timestamp: u64,
        batch: Option<&str>,
        write: &mut SessionWrite,
    ) -> Result<()> {
        let nick = self.display_nick(channel.guild_id, author);
        self.send_privmsg(
            channel, &nick, id, body, reply, timestamp, batch, None, write,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_privmsg(
        &self,
        channel: &ChannelRef,
        nick: &str,
        id: EventId,
        body: &str,
        reply: Option<EventId>,
        timestamp: u64,
        batch: Option<&str>,
        edit: Option<EventId>,
        write: &mut SessionWrite,
    ) -> Result<()> {
        let mut message = Message::new("PRIVMSG");
        message.prefix = Some(format!("{nick}!u@{SERVER}"));
        message.params = vec![channel.name.clone(), sanitize_text(body)];
        if self.caps.contains("message-tags") {
            message.set_tag("msgid", Some(id.to_hex()));
            if self.caps.contains("server-time") {
                message.set_tag("time", Some(server_time(timestamp)));
            }
            if self.caps.contains("draft/reply")
                && let Some(reply) = reply
            {
                message.set_tag("+draft/reply", Some(reply.to_hex()));
            }
            if let Some(edit) = edit {
                message.set_tag("+draft/edit", Some(edit.to_hex()));
            }
            if let Some(batch) = batch {
                message.set_tag("batch", Some(batch.to_string()));
            }
        }
        self.send_message(write, &message).await
    }

    async fn on_client_event(
        &mut self,
        event: ClientEvent,
        write: &mut SessionWrite,
    ) -> Result<()> {
        let ClientEvent::Event { guild_id, event } = event else {
            return Ok(());
        };
        if !self.gateway.is_exposed_guild(guild_id) {
            return Ok(());
        }

        // Roster changes carry no channel id; they still need to reach every
        // session that has joined anything in this guild.
        match &event.body.kind {
            EventKind::MemberRenamed { display_name } => {
                if self
                    .joined
                    .values()
                    .any(|joined| joined.guild_id == guild_id)
                {
                    let old = self.display_nick(guild_id, event.body.author);
                    let new = self.set_member_nick(guild_id, event.body.author, display_name);
                    if old != new {
                        self.send_line(write, &format!(":{old}!u@{SERVER} NICK :{new}"))
                            .await?;
                    }
                }
                return Ok(());
            }
            EventKind::MemberJoined { display_name } => {
                self.set_member_nick(guild_id, event.body.author, display_name);
                return Ok(());
            }
            _ => {}
        }

        let Some(channel_id) = event.body.channel_id else {
            return Ok(());
        };
        let Some(channel) = self.joined_by_id(guild_id, channel_id) else {
            return Ok(());
        };

        match &event.body.kind {
            EventKind::Message { body }
            | EventKind::MessageV2 { body, .. }
            | EventKind::MessageV3 { body, .. } => {
                let Ok(id) = event.id() else { return Ok(()) };
                if !self.seen.insert(id) {
                    return Ok(());
                }
                let nick = self.display_nick(guild_id, event.body.author);
                let reply = match &event.body.kind {
                    EventKind::MessageV2 { reply_to, .. }
                    | EventKind::MessageV3 { reply_to, .. } => *reply_to,
                    _ => None,
                };
                self.send_privmsg(
                    &channel,
                    &nick,
                    id,
                    body,
                    reply,
                    event.body.timestamp,
                    None,
                    None,
                    write,
                )
                .await?;
            }
            EventKind::MessageEdited { target, .. } => {
                let nick = self.display_nick(guild_id, event.body.author);
                self.send_notice(write, &channel.name, &format!("{nick} edited {target}"))
                    .await?;
            }
            EventKind::MessageDeleted { target } => {
                let nick = self.display_nick(guild_id, event.body.author);
                self.send_notice(write, &channel.name, &format!("{nick} deleted {target}"))
                    .await?;
            }
            EventKind::ReactionAdded { target, emoji } => {
                self.send_live_reaction(
                    &channel,
                    guild_id,
                    event.body.author,
                    *target,
                    emoji,
                    true,
                    write,
                )
                .await?;
            }
            EventKind::ReactionRemoved { target, emoji } => {
                self.send_live_reaction(
                    &channel,
                    guild_id,
                    event.body.author,
                    *target,
                    emoji,
                    false,
                    write,
                )
                .await?;
            }
            _ => {}
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_live_reaction(
        &self,
        channel: &ChannelRef,
        guild_id: GuildId,
        author: AuthorId,
        target: EventId,
        emoji: &str,
        add: bool,
        write: &mut SessionWrite,
    ) -> Result<()> {
        if !self.caps.contains("message-tags") || !self.caps.contains("draft/react") {
            return Ok(());
        }
        let nick = self.display_nick(guild_id, author);
        let mut message = Message::new("TAGMSG");
        message.prefix = Some(format!("{nick}!u@{SERVER}"));
        message.params = vec![channel.name.clone()];
        message.set_tag(
            if add {
                "+draft/react"
            } else {
                "+draft/unreact"
            },
            Some(emoji.to_string()),
        );
        message.set_tag("+draft/reply", Some(target.to_hex()));
        if self.caps.contains("server-time") {
            message.set_tag("time", Some(server_time(now_timestamp())));
        }
        self.send_message(write, &message).await
    }

    async fn handle_mode(&self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(target) = message.params.first() else {
            self.send_numeric(write, "461", &["MODE"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        if target.starts_with('#') {
            self.send_numeric(write, "324", &[target, "+nt"], "")
                .await?;
        } else {
            self.send_numeric(write, "221", &["+i"], "").await?;
        }
        Ok(())
    }

    async fn handle_topic(&self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(target) = message.params.first() else {
            self.send_numeric(write, "461", &["TOPIC"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        if message.params.len() > 1 {
            self.send_numeric(write, "482", &[target], "You are not a channel operator")
                .await?;
            return Ok(());
        }
        self.send_numeric(write, "331", &[target], "No topic is set")
            .await
    }

    async fn handle_who(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(target) = message.params.first() else {
            self.send_numeric(write, "315", &["*"], "End of /WHO list")
                .await?;
            return Ok(());
        };
        let Some(channel) = self.exposed(target) else {
            self.send_numeric(write, "315", &[target], "End of /WHO list")
                .await?;
            return Ok(());
        };
        let members = self.gateway.client.list_members(channel.guild_id)?;
        for member in members {
            let nick = self.display_nick(channel.guild_id, member.author);
            let realname = format!("0 {}", member.display_name);
            self.send_numeric(
                write,
                "352",
                &[&channel.name, "u", SERVER, SERVER, &nick, "H"],
                &realname,
            )
            .await?;
        }
        self.send_numeric(write, "315", &[&channel.name], "End of /WHO list")
            .await
    }

    async fn handle_whois(&mut self, message: &Message, write: &mut SessionWrite) -> Result<()> {
        let Some(nick) = message.params.first() else {
            self.send_numeric(write, "461", &["WHOIS"], "Not enough parameters")
                .await?;
            return Ok(());
        };
        let found = self.gateway.guilds.iter().find_map(|guild| {
            self.author_for_nick(guild.meta.id, nick)
                .map(|author| (guild.meta.id, author))
        });
        let Some((guild_id, author)) = found else {
            self.send_numeric(write, "401", &[nick], "No such nick/channel")
                .await?;
            self.send_numeric(write, "318", &[nick], "End of /WHOIS list")
                .await?;
            return Ok(());
        };
        let display = self
            .nicks
            .get(&guild_id)
            .and_then(|map| map.get(&author))
            .cloned()
            .unwrap_or_else(|| nick.clone());
        self.send_numeric(write, "311", &[nick, "u", SERVER, "*"], &display)
            .await?;
        let channels: Vec<String> = self
            .joined
            .values()
            .filter(|joined| joined.guild_id == guild_id)
            .map(|joined| joined.name.clone())
            .collect();
        if !channels.is_empty() {
            self.send_numeric(write, "319", &[nick], &channels.join(" "))
                .await?;
        }
        self.send_numeric(write, "318", &[nick], "End of /WHOIS list")
            .await
    }

    async fn handle_list(&self, write: &mut SessionWrite) -> Result<()> {
        self.send_numeric(write, "321", &["Channel", "Users  Name"], "Channel list")
            .await?;
        for channel in &self.gateway.channels {
            let users = self
                .gateway
                .client
                .list_members(channel.guild_id)
                .map(|members| members.len())
                .unwrap_or(0);
            self.send_numeric(
                write,
                "322",
                &[&channel.name, &users.to_string()],
                "ovvc text channel",
            )
            .await?;
        }
        self.send_numeric(write, "323", &[], "End of /LIST").await
    }

    fn exposed(&self, target: &str) -> Option<ChannelRef> {
        self.gateway.channel(target).map(|channel| ChannelRef {
            guild_id: channel.guild_id,
            channel_id: channel.meta.id,
            name: channel.name.clone(),
        })
    }

    fn joined_target(&self, target: &str) -> Option<ChannelRef> {
        let channel = self.gateway.channel(target)?;
        self.joined
            .get(&(channel.guild_id, channel.meta.id))
            .map(|joined| ChannelRef {
                guild_id: joined.guild_id,
                channel_id: joined.channel_id,
                name: joined.name.clone(),
            })
    }

    fn joined_by_id(&self, guild_id: GuildId, channel_id: ChannelId) -> Option<ChannelRef> {
        self.joined
            .get(&(guild_id, channel_id))
            .map(|joined| ChannelRef {
                guild_id: joined.guild_id,
                channel_id: joined.channel_id,
                name: joined.name.clone(),
            })
    }

    fn self_prefix(&self) -> String {
        format!(
            "{}!u@{SERVER}",
            self.nick.clone().unwrap_or_else(|| "*".to_string())
        )
    }

    fn nick_for(&self, guild_id: GuildId, author: AuthorId) -> String {
        self.nicks
            .get(&guild_id)
            .and_then(|map| map.get(&author))
            .cloned()
            .unwrap_or_else(|| self.gateway.nick_for(guild_id, author))
    }

    /// The IRC nick this connection uses for an author. The attached author
    /// uses this session's chosen nick so its own echo and NAMES entry match
    /// what the client registered as; every other author uses the roster nick.
    fn display_nick(&self, guild_id: GuildId, author: AuthorId) -> String {
        if author == self.gateway.author
            && let Some(nick) = self.nick.as_deref()
        {
            return nick.to_string();
        }
        self.nick_for(guild_id, author)
    }

    fn author_for_nick(&self, guild_id: GuildId, nick: &str) -> Option<AuthorId> {
        self.reverse_nicks
            .get(&guild_id)
            .and_then(|map| map.get(&nick.to_ascii_lowercase()))
            .copied()
            .or_else(|| self.gateway.author_for_nick(guild_id, nick))
    }

    fn nick_known(&self, nick: &str) -> bool {
        self.gateway
            .guilds
            .iter()
            .any(|guild| self.author_for_nick(guild.meta.id, nick).is_some())
    }

    fn set_member_nick(
        &mut self,
        guild_id: GuildId,
        author: AuthorId,
        display_name: &str,
    ) -> String {
        let old = self
            .nicks
            .get_mut(&guild_id)
            .and_then(|map| map.remove(&author));
        if let Some(old) = &old
            && let Some(reverse) = self.reverse_nicks.get_mut(&guild_id)
        {
            reverse.remove(&old.to_ascii_lowercase());
        }
        let base = sanitize_nick(display_name);
        let mut nick = base.clone();
        let reverse = self.reverse_nicks.entry(guild_id).or_default();
        if reverse
            .get(&nick.to_ascii_lowercase())
            .is_some_and(|existing| *existing != author)
        {
            nick = format!("{base}-{}", author.short());
        }
        let mut counter = 2;
        while reverse
            .get(&nick.to_ascii_lowercase())
            .is_some_and(|existing| *existing != author)
        {
            nick = format!("{base}-{}-{counter}", author.short());
            counter += 1;
        }
        reverse.insert(nick.to_ascii_lowercase(), author);
        self.nicks
            .entry(guild_id)
            .or_default()
            .insert(author, nick.clone());
        nick
    }

    fn allow_privmsg(&mut self) -> bool {
        if !self.limit_privmsg.allow() {
            return false;
        }
        let key = self
            .token
            .clone()
            .unwrap_or_else(|| "<loopback>".to_string());
        self.gateway.token_limits.allow_privmsg(&key)
    }

    fn allow_tagmsg(&mut self) -> bool {
        if !self.limit_tagmsg.allow() {
            return false;
        }
        let key = self
            .token
            .clone()
            .unwrap_or_else(|| "<loopback>".to_string());
        self.gateway.token_limits.allow_tagmsg(&key)
    }

    fn allow_join(&mut self) -> bool {
        if !self.limit_join.allow() {
            return false;
        }
        let key = self
            .token
            .clone()
            .unwrap_or_else(|| "<loopback>".to_string());
        self.gateway.token_limits.allow_join(&key)
    }

    fn owns_event(&self, channel: &ChannelRef, target: EventId) -> Result<bool> {
        let scan = self.gateway.config.history_scan_limit;
        let events = self
            .gateway
            .client
            .history(channel.guild_id, channel.channel_id, scan)?;
        Ok(events.iter().any(|event| {
            event.id().ok().as_ref() == Some(&target) && event.body.author == self.gateway.author
        }))
    }

    fn trim_seen(&mut self) {
        if self.seen.len() > MAX_SEEN {
            self.seen.clear();
        }
    }

    fn release(&mut self) {
        if let Some(token) = self.token.take() {
            self.gateway.token_limits.end_session(&token);
        }
        if let Some(nick) = self.nick.take() {
            self.gateway.nick_registry.release(&nick, self.id);
        }
        self.joined.clear();
    }
}

fn parse_event_id(value: &str) -> Option<EventId> {
    EventId::from_str(value.trim()).ok()
}

fn msgref_id(value: &str) -> Option<EventId> {
    value.trim().strip_prefix("msgid=").and_then(parse_event_id)
}

fn sanitize_text(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if matches!(ch, '\0' | '\r' | '\n') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

fn sanitize_user(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace())
        .collect()
}

fn message_parts(kind: &EventKind) -> Option<(&str, Option<EventId>)> {
    match kind {
        EventKind::Message { body } => Some((body, None)),
        EventKind::MessageV2 { body, reply_to, .. }
        | EventKind::MessageV3 { body, reply_to, .. } => Some((body, *reply_to)),
        _ => None,
    }
}

fn strip_ctcp_action(value: &str) -> String {
    let trimmed = value.trim();
    if let Some(inner) = trimmed
        .strip_prefix("\u{1}ACTION ")
        .and_then(|rest| rest.strip_suffix('\u{1}'))
    {
        // The action flag has no home in the current event model; the body is
        // stored as text and the flag is documented as lost until a dedicated
        // kind exists (which this gateway must not add).
        return inner.to_string();
    }
    value.to_string()
}

fn server_time(timestamp: u64) -> String {
    let dt = time::OffsetDateTime::from_unix_timestamp(timestamp as i64)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z",
        dt.year(),
        dt.month() as u8,
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn now_timestamp() -> u64 {
    time::OffsetDateTime::now_utc()
        .unix_timestamp()
        .try_into()
        .unwrap_or(0)
}

/// What a CAP command should make the session do.
#[derive(Debug, PartialEq, Eq)]
enum CapOutcome {
    /// Write this line verbatim.
    Line(String),
    /// Reply `410` for this subcommand.
    Invalid(String),
    /// Negotiation is over; try to complete registration.
    End,
    /// Nothing to write.
    Ignore,
}

/// Apply one CAP command to the negotiation state.
///
/// This is deliberately free of I/O so the state machine can be exercised
/// without a daemon connection; [`Session::handle_cap`] owns the writing.
fn negotiate_cap(
    negotiating: &mut bool,
    version: &mut u16,
    caps: &mut HashSet<String>,
    supported: &[String],
    message: &Message,
) -> CapOutcome {
    let subcommand = message
        .params
        .first()
        .map(|value| value.to_ascii_uppercase())
        .unwrap_or_default();
    match subcommand.as_str() {
        "LS" => {
            *negotiating = true;
            *version = message
                .params
                .get(1)
                .and_then(|value| value.parse::<u16>().ok())
                .unwrap_or(0);
            CapOutcome::Line(format!(":{SERVER} CAP * LS :{}", supported.join(" ")))
        }
        "LIST" => {
            let mut enabled: Vec<String> = caps.iter().cloned().collect();
            enabled.sort();
            CapOutcome::Line(format!(":{SERVER} CAP * LIST :{}", enabled.join(" ")))
        }
        "REQ" => {
            let requested = message.params.get(1).cloned().unwrap_or_default();
            let wanted: Vec<&str> = requested.split_whitespace().collect();
            let available: HashSet<String> = supported
                .iter()
                .map(|cap| cap.split('=').next().unwrap_or(cap.as_str()).to_string())
                .collect();
            if wanted.is_empty() {
                return CapOutcome::Invalid("REQ".to_string());
            }
            if wanted.iter().all(|cap| available.contains(*cap)) {
                for cap in &wanted {
                    caps.insert((*cap).to_string());
                }
                CapOutcome::Line(format!(":{SERVER} CAP * ACK :{requested}"))
            } else {
                CapOutcome::Line(format!(":{SERVER} CAP * NAK :{requested}"))
            }
        }
        "END" => {
            *negotiating = false;
            CapOutcome::End
        }
        "ACK" | "NAK" => CapOutcome::Ignore,
        other => CapOutcome::Invalid(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap_message(params: &[&str]) -> Message {
        let mut message = Message::new("CAP");
        message.params = params.iter().map(|param| (*param).to_string()).collect();
        message
    }

    fn supported() -> Vec<String> {
        vec![
            "message-tags".to_string(),
            "server-time".to_string(),
            "batch".to_string(),
            "sasl=PLAIN".to_string(),
        ]
    }

    fn state() -> (bool, u16, HashSet<String>) {
        (false, 0, HashSet::new())
    }

    #[test]
    fn cap_ls_302_advertises_the_supported_set() {
        let (mut negotiating, mut version, mut caps) = state();
        let outcome = negotiate_cap(
            &mut negotiating,
            &mut version,
            &mut caps,
            &supported(),
            &cap_message(&["LS", "302"]),
        );

        assert_eq!(
            outcome,
            CapOutcome::Line(
                ":ovvc.local CAP * LS :message-tags server-time batch sasl=PLAIN".to_string()
            )
        );
        assert!(negotiating);
        assert_eq!(version, 302);
    }

    #[test]
    fn cap_req_for_advertised_caps_is_acked_and_enabled() {
        let (mut negotiating, mut version, mut caps) = state();
        let outcome = negotiate_cap(
            &mut negotiating,
            &mut version,
            &mut caps,
            &supported(),
            &cap_message(&["REQ", "message-tags batch"]),
        );

        assert_eq!(
            outcome,
            CapOutcome::Line(":ovvc.local CAP * ACK :message-tags batch".to_string())
        );
        assert!(caps.contains("message-tags"));
        assert!(caps.contains("batch"));
        assert_eq!(caps.len(), 2);
    }

    #[test]
    fn cap_req_matches_a_capability_name_before_its_value() {
        let (mut negotiating, mut version, mut caps) = state();
        let outcome = negotiate_cap(
            &mut negotiating,
            &mut version,
            &mut caps,
            &supported(),
            &cap_message(&["REQ", "sasl"]),
        );

        assert_eq!(
            outcome,
            CapOutcome::Line(":ovvc.local CAP * ACK :sasl".to_string())
        );
        assert!(caps.contains("sasl"));
    }

    #[test]
    fn cap_req_for_an_unadvertised_cap_is_naked() {
        let (mut negotiating, mut version, mut caps) = state();
        let outcome = negotiate_cap(
            &mut negotiating,
            &mut version,
            &mut caps,
            &supported(),
            &cap_message(&["REQ", "message-tags mystery"]),
        );

        assert_eq!(
            outcome,
            CapOutcome::Line(":ovvc.local CAP * NAK :message-tags mystery".to_string())
        );
        assert!(caps.is_empty(), "a NAK enables nothing");
    }

    #[test]
    fn cap_end_finishes_negotiation() {
        let mut caps = HashSet::new();
        let mut negotiating = true;
        let mut version = 302;
        let outcome = negotiate_cap(
            &mut negotiating,
            &mut version,
            &mut caps,
            &supported(),
            &cap_message(&["END"]),
        );

        assert_eq!(outcome, CapOutcome::End);
        assert!(!negotiating);
    }

    #[test]
    fn cap_lists_only_what_was_enabled() {
        let mut caps = HashSet::new();
        caps.insert("server-time".to_string());
        caps.insert("batch".to_string());
        let mut negotiating = false;
        let mut version = 0;
        let outcome = negotiate_cap(
            &mut negotiating,
            &mut version,
            &mut caps,
            &supported(),
            &cap_message(&["LIST"]),
        );

        assert_eq!(
            outcome,
            CapOutcome::Line(":ovvc.local CAP * LIST :batch server-time".to_string())
        );
    }

    #[test]
    fn cap_refuses_an_empty_req_and_an_unknown_subcommand() {
        let (mut negotiating, mut version, mut caps) = state();
        assert_eq!(
            negotiate_cap(
                &mut negotiating,
                &mut version,
                &mut caps,
                &supported(),
                &cap_message(&["REQ"]),
            ),
            CapOutcome::Invalid("REQ".to_string())
        );
        assert_eq!(
            negotiate_cap(
                &mut negotiating,
                &mut version,
                &mut caps,
                &supported(),
                &cap_message(&["WAT"]),
            ),
            CapOutcome::Invalid("WAT".to_string())
        );
        assert_eq!(
            negotiate_cap(
                &mut negotiating,
                &mut version,
                &mut caps,
                &supported(),
                &cap_message(&["ACK", "batch"]),
            ),
            CapOutcome::Ignore
        );
    }
}
