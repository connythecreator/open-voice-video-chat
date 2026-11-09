//! A daemon-attached frontend client.
//!
//! [`RemoteClient`] mirrors the local [`ovvc_client::Client`] surface, but
//! every call becomes an [`ovvc_ipc::Op`] on the Unix socket. The daemon stays
//! the only process that opens redb, so several frontends (CLI, TUI, GUI) can
//! share one data directory without fighting over the store lock.
//!
//! [`Frontend`] is the small trait the terminal frontend programs against. The
//! direct [`ovvc_client::Client`] implements it too, so the TUI's widget tests
//! can keep using an in-memory store while the real binary talks to the daemon.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use ovvc_client::{
    AuthorId, ChannelId, ChannelMeta, Client, ClientError, ClientEvent, EventId, GuildId,
    GuildMeta, Invite, MemberInfo, Multiaddr, NetworkOptions, PeerId, SignedEvent,
};
use ovvc_core::CoreError;
use ovvc_ipc::{
    DaemonClient, DaemonEvent, ErrorKind, Op, Reply, default_socket_path, read_daemon_info,
};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

pub type ClientResult<T> = std::result::Result<T, ClientError>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The slice of the client surface the terminal frontend uses.
///
/// Calls are synchronous because the TUI's input and draw code is synchronous;
/// the daemon-backed implementation runs each request on a private runtime.
pub trait Frontend: Send + Sync + 'static {
    fn author_id(&self) -> AuthorId;
    fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>>;
    fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta>;
    fn create_guild(&self, name: &str) -> ClientResult<GuildMeta>;
    fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>>;
    fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta>;
    fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta>;
    fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>>;
    fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()>;
    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>>;
    fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent>;
    fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite>;
    fn peer_id(&self, guild_id: GuildId) -> Option<PeerId>;
    fn subscribe(&self) -> broadcast::Receiver<ClientEvent>;
    fn connect<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>>;
    fn join_guild<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>>;
    fn disconnect(&self, guild_id: GuildId);
}

impl Frontend for RemoteClient {
    fn author_id(&self) -> AuthorId {
        RemoteClient::author_id(self)
    }

    fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>> {
        RemoteClient::list_guilds(self)
    }

    fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta> {
        RemoteClient::find_guild(self, needle)
    }

    fn create_guild(&self, name: &str) -> ClientResult<GuildMeta> {
        RemoteClient::create_guild(self, name)
    }

    fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>> {
        RemoteClient::list_channels(self, guild_id)
    }

    fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta> {
        RemoteClient::find_channel(self, guild_id, needle)
    }

    fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta> {
        RemoteClient::default_channel(self, guild_id)
    }

    fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>> {
        RemoteClient::list_members(self, guild_id)
    }

    fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()> {
        RemoteClient::set_display_name(self, guild_id, display_name)
    }

    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>> {
        RemoteClient::history(self, guild_id, channel_id, limit)
    }

    fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent> {
        RemoteClient::post_message_full(self, guild_id, channel_id, body, reply_to, mentions)
    }

    fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite> {
        RemoteClient::create_invite(self, guild_id, peers, expires_in_secs)
    }

    fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        RemoteClient::peer_id(self, guild_id)
    }

    fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        RemoteClient::subscribe(self)
    }

    fn connect<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>> {
        self.connect_async(guild_id, options)
    }

    fn join_guild<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>> {
        self.join_guild_async(invite, options)
    }

    fn disconnect(&self, guild_id: GuildId) {
        RemoteClient::disconnect(self, guild_id);
    }
}

impl Frontend for Client {
    fn author_id(&self) -> AuthorId {
        Client::author_id(self)
    }

    fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>> {
        Client::list_guilds(self)
    }

    fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta> {
        Client::find_guild(self, needle)
    }

    fn create_guild(&self, name: &str) -> ClientResult<GuildMeta> {
        Client::create_guild(self, name)
    }

    fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>> {
        Client::list_channels(self, guild_id)
    }

    fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta> {
        Client::find_channel(self, guild_id, needle)
    }

    fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta> {
        Client::default_channel(self, guild_id)
    }

    fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>> {
        Client::list_members(self, guild_id)
    }

    fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()> {
        Client::set_display_name(self, guild_id, display_name)
    }

    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>> {
        Client::history(self, guild_id, channel_id, limit)
    }

    fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent> {
        Client::post_message_full(self, guild_id, channel_id, body, reply_to, mentions)
    }

    fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite> {
        Client::create_invite(self, guild_id, peers, expires_in_secs)
    }

    fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        Client::peer_id(self, guild_id)
    }

    fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        Client::subscribe(self)
    }

    fn connect<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>> {
        Box::pin(Client::connect(self, guild_id, options))
    }

    fn join_guild<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>> {
        Box::pin(Client::join_guild(self, invite, options))
    }

    fn disconnect(&self, guild_id: GuildId) {
        Client::disconnect(self, guild_id);
    }
}

/// How [`RemoteClient::connect`] reaches the daemon.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Start `ovvc-daemon` when nothing is listening on the socket.
    pub spawn_daemon: bool,
    /// Override socket discovery. By default the record in `daemon.json` is
    /// used, falling back to the per-user runtime path.
    pub socket: Option<PathBuf>,
    /// How long to wait for the handshake.
    pub timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            spawn_daemon: true,
            socket: None,
            timeout: Duration::from_secs(10),
        }
    }
}

/// A frontend client that talks to the local daemon over its Unix socket.
pub struct RemoteClient {
    client: DaemonClient,
    events: broadcast::Sender<ClientEvent>,
    forwarder: JoinHandle<()>,
    author_id: AuthorId,
    public_key_hex: String,
    peer_id: Option<String>,
    data_dir: PathBuf,
    socket: PathBuf,
    /// Kept last so it is shut down after the handles above.
    runtime: Option<tokio::runtime::Runtime>,
}

impl RemoteClient {
    /// Attach to the daemon for `data_dir`, starting one if allowed and
    /// needed. Blocks until the handshake completes.
    pub fn attach(data_dir: impl AsRef<Path>, options: ConnectOptions) -> ClientResult<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let socket = options
            .socket
            .clone()
            .unwrap_or_else(|| resolve_socket(&data_dir));

        if options.spawn_daemon && !socket_ready(&socket, Duration::from_millis(600)) {
            spawn_daemon(&data_dir, &socket);
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("ovvc-remote")
            .build()
            .map_err(|error| {
                ClientError::Network(anyhow!("creating the frontend runtime: {error}"))
            })?;

        let client = {
            let _enter = runtime.enter();
            DaemonClient::new(&socket)
        };
        let connection =
            drive(&runtime, client.wait_connected(options.timeout)).map_err(to_client_error)?;
        let welcome = match connection.daemon {
            Some(welcome) => welcome,
            None => {
                return Err(ClientError::Network(anyhow!(
                    "daemon at {} did not send a welcome",
                    socket.display()
                )));
            }
        };

        let (events, _) = broadcast::channel(1024);
        let mut daemon_events = client.subscribe();
        let forward = events.clone();
        let forwarder = runtime.spawn(async move {
            loop {
                match daemon_events.recv().await {
                    Ok(event) => {
                        if let Some(event) = map_event(event) {
                            let _ = forward.send(event);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Ok(Self {
            client,
            events,
            forwarder,
            author_id: welcome.author_id,
            public_key_hex: welcome.public_key_hex,
            peer_id: welcome.peer_id,
            data_dir,
            socket,
            runtime: Some(runtime),
        })
    }

    pub fn author_id(&self) -> AuthorId {
        self.author_id
    }

    pub fn public_key_hex(&self) -> &str {
        &self.public_key_hex
    }

    /// The daemon's transport peer id, as announced during the handshake.
    pub fn daemon_peer_id(&self) -> Option<&str> {
        self.peer_id.as_deref()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>> {
        match self.call(Op::ListGuilds)? {
            Reply::Guilds(guilds) => Ok(guilds),
            other => Err(unexpected(other)),
        }
    }

    pub fn get_guild(&self, guild_id: GuildId) -> ClientResult<Option<GuildMeta>> {
        match self.call(Op::GetGuild { guild_id })? {
            Reply::Guild(guild) => Ok(guild),
            other => Err(unexpected(other)),
        }
    }

    pub fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta> {
        let needle = needle.trim();
        if let Ok(id) = needle.parse::<GuildId>()
            && let Some(guild) = self.get_guild(id)?
        {
            return Ok(guild);
        }
        let matches: Vec<_> = self
            .list_guilds()?
            .into_iter()
            .filter(|guild| guild.name == needle || guild.id.to_hex().starts_with(needle))
            .collect();
        choose_one(matches, "guild", needle)
    }

    pub fn create_guild(&self, name: &str) -> ClientResult<GuildMeta> {
        match self.call(Op::CreateGuild {
            name: name.to_string(),
        })? {
            Reply::GuildCreated(guild) => Ok(guild),
            other => Err(unexpected(other)),
        }
    }

    pub fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>> {
        match self.call(Op::ListChannels { guild_id })? {
            Reply::Channels(channels) => Ok(channels),
            other => Err(unexpected(other)),
        }
    }

    pub fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta> {
        let needle = needle.trim().trim_start_matches('#');
        let channels = self.list_channels(guild_id)?;
        if let Some(channel) = channels.iter().find(|channel| channel.name == needle) {
            return Ok(channel.clone());
        }
        let matches: Vec<_> = channels
            .into_iter()
            .filter(|channel| channel.id.to_hex().starts_with(needle))
            .collect();
        choose_one(matches, "channel", needle)
    }

    pub fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta> {
        let channels = self.list_channels(guild_id)?;
        channels
            .iter()
            .find(|channel| channel.name == "general")
            .or_else(|| channels.first())
            .cloned()
            .ok_or_else(|| {
                ClientError::Core(CoreError::NotFound(format!("channel in guild {guild_id}")))
            })
    }

    pub fn create_channel(&self, guild_id: GuildId, name: &str) -> ClientResult<ChannelMeta> {
        match self.call(Op::CreateChannel {
            guild_id,
            name: name.to_string(),
        })? {
            Reply::Channel(channel) => Ok(channel),
            other => Err(unexpected(other)),
        }
    }

    pub fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>> {
        match self.call(Op::ListMembers { guild_id })? {
            Reply::Members(members) => Ok(members),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()> {
        self.expect_unit(Op::SetDisplayName {
            guild_id,
            display_name: display_name.to_string(),
        })
    }

    pub fn leave_guild(&self, guild_id: GuildId) -> ClientResult<()> {
        self.expect_unit(Op::LeaveGuild { guild_id })
    }

    pub fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>> {
        match self.call(Op::History {
            guild_id,
            channel_id,
            limit,
        })? {
            Reply::Events(events) => Ok(events),
            other => Err(unexpected(other)),
        }
    }

    pub fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::PostMessageFull {
            guild_id,
            channel_id,
            body: body.to_string(),
            reply_to,
            mentions: mentions.to_vec(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn edit_message(
        &self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::EditMessage {
            guild_id,
            target,
            body: body.to_string(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn delete_message(&self, guild_id: GuildId, target: EventId) -> ClientResult<SignedEvent> {
        match self.call(Op::DeleteMessage { guild_id, target })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite> {
        match self.call(Op::CreateInvite {
            guild_id,
            peers,
            expires_in_secs,
        })? {
            Reply::Invite(invite) => Ok(invite),
            other => Err(unexpected(other)),
        }
    }

    /// The daemon's peer id for a guild, or `None` while the guild has no
    /// running network node.
    pub fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        let reply = self.call(Op::ConnectionState { guild_id }).ok()?;
        match reply {
            Reply::Connection(state) => state.peer_id.and_then(|peer| peer.parse().ok()),
            _ => None,
        }
    }

    pub fn lookup(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<()> {
        self.expect_unit(Op::Lookup { guild_id, author })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    /// Blocking form of [`RemoteClient::connect_async`].
    pub fn connect(&self, guild_id: GuildId, options: NetworkOptions) -> ClientResult<()> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("remote client used after drop");
        drive(runtime, self.connect_async(guild_id, options))
    }

    /// Blocking form of [`RemoteClient::join_guild_async`].
    pub fn join_guild(&self, invite: &Invite, options: NetworkOptions) -> ClientResult<GuildMeta> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("remote client used after drop");
        drive(runtime, self.join_guild_async(invite, options))
    }

    pub fn connect_async<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>> {
        Box::pin(async move {
            match self
                .client
                .call(Op::Connect {
                    guild_id,
                    options: options_dto(&options),
                })
                .await
                .map_err(to_client_error)?
            {
                Reply::Unit => Ok(()),
                other => Err(unexpected(other)),
            }
        })
    }

    pub fn join_guild_async<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>> {
        Box::pin(async move {
            let encoded = invite.encode().map_err(ClientError::Core)?;
            let reply = self
                .client
                .call(Op::JoinGuild {
                    invite: encoded,
                    options: options_dto(&options),
                })
                .await
                .map_err(to_client_error)?;
            match reply {
                Reply::Guild(Some(guild)) => Ok(guild),
                other => Err(unexpected(other)),
            }
        })
    }

    pub fn disconnect(&self, guild_id: GuildId) {
        let _ = self.call(Op::Disconnect { guild_id });
    }

    fn expect_unit(&self, op: Op) -> ClientResult<()> {
        match self.call(op)? {
            Reply::Unit => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    fn call(&self, op: Op) -> ClientResult<Reply> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("remote client used after drop");
        drive(runtime, async { self.client.call(op).await }).map_err(to_client_error)
    }
}

impl Drop for RemoteClient {
    fn drop(&mut self) {
        self.forwarder.abort();
        if let Some(runtime) = self.runtime.take() {
            // The TUI holds this value inside its own async runtime, where
            // dropping a runtime would block or panic.
            runtime.shutdown_background();
        }
    }
}

/// Run `future` on a private runtime from synchronous code.
///
/// Inside an async context the current worker is released first; this assumes
/// a multi-threaded runtime, which every ovvc frontend uses.
fn drive<F: Future>(runtime: &tokio::runtime::Runtime, future: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(|| runtime.block_on(future)),
        Err(_) => runtime.block_on(future),
    }
}

fn to_client_error(error: ovvc_ipc::IpcError) -> ClientError {
    match error.kind {
        ErrorKind::NotFound => ClientError::Core(CoreError::NotFound(error.message)),
        ErrorKind::InvalidInput => ClientError::Core(CoreError::InvalidInput(error.message)),
        ErrorKind::NotConnected => ClientError::Network(anyhow!(
            "{}; run `ovvc-daemon --data-dir <dir>` or start a frontend that spawns it",
            error.message
        )),
        _ => ClientError::Network(anyhow!(error.message)),
    }
}

fn unexpected(reply: Reply) -> ClientError {
    ClientError::Network(anyhow!("unexpected daemon reply: {reply:?}"))
}

fn options_dto(options: &NetworkOptions) -> ovvc_ipc::NetworkOptionsDto {
    ovvc_ipc::NetworkOptionsDto {
        listen: options.listen.iter().map(ToString::to_string).collect(),
        dial: options.dial.iter().map(ToString::to_string).collect(),
        relay: options.relay.as_ref().map(ToString::to_string),
        upnp: options.upnp,
        natpmp: options.natpmp,
    }
}

fn choose_one<T>(matches: Vec<T>, kind: &str, needle: &str) -> ClientResult<T> {
    match matches.len() {
        0 => Err(ClientError::Core(CoreError::NotFound(format!(
            "{kind} '{needle}'"
        )))),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => Err(ClientError::Core(CoreError::InvalidInput(format!(
            "{kind} '{needle}' is ambiguous"
        )))),
    }
}

fn resolve_socket(data_dir: &Path) -> PathBuf {
    read_daemon_info(data_dir)
        .ok()
        .flatten()
        .map(|info| PathBuf::from(info.socket))
        .unwrap_or_else(|| default_socket_path(data_dir))
}

fn socket_ready(socket: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Start the sibling daemon binary, then wait for its socket.
fn spawn_daemon(data_dir: &Path, socket: &Path) {
    let binary = daemon_binary();
    let _ = std::process::Command::new(&binary)
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--socket")
        .arg(socket)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let _ = socket_ready(socket, Duration::from_secs(5));
}

fn daemon_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("OVVC_DAEMON") {
        return PathBuf::from(path);
    }
    if let Some(sibling) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|parent| parent.join("ovvc-daemon")))
        .filter(|path| path.is_file())
    {
        return sibling;
    }
    PathBuf::from("ovvc-daemon")
}

fn map_event(event: DaemonEvent) -> Option<ClientEvent> {
    Some(match event {
        DaemonEvent::Listening { guild_id, address } => ClientEvent::Listening {
            guild_id,
            address: address.parse::<Multiaddr>().ok()?,
        },
        DaemonEvent::ExternalAddr { guild_id, address } => ClientEvent::ExternalAddr {
            guild_id,
            address: address.parse::<Multiaddr>().ok()?,
        },
        DaemonEvent::ExternalAddrRemoved { guild_id, address } => {
            ClientEvent::ExternalAddrRemoved {
                guild_id,
                address: address.parse::<Multiaddr>().ok()?,
            }
        }
        DaemonEvent::PeerConnected { guild_id, peer, .. } => ClientEvent::PeerConnected {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
        },
        DaemonEvent::PeerDisconnected { guild_id, peer, .. } => ClientEvent::PeerDisconnected {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
        },
        DaemonEvent::HolePunch {
            guild_id,
            peer,
            success,
        } => ClientEvent::HolePunch {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
            success,
        },
        DaemonEvent::Synced { guild_id, peer } => ClientEvent::Synced {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
        },
        DaemonEvent::Event {
            guild_id, event, ..
        } => ClientEvent::Event { guild_id, event },
        DaemonEvent::Control {
            guild_id, frame, ..
        } => ClientEvent::Control { guild_id, frame },
        DaemonEvent::Error { guild_id, message } => ClientEvent::Error { guild_id, message },
        DaemonEvent::Connected { .. }
        | DaemonEvent::Disconnected { .. }
        | DaemonEvent::ControlState { .. }
        | DaemonEvent::Typing { .. }
        | DaemonEvent::TypingEnded { .. }
        | DaemonEvent::Presence { .. } => return None,
    })
}
