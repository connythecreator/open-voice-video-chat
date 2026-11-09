use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use directories::ProjectDirs;
use ovvc_client::{
    AuthorId, ChannelId, ChannelMeta, ClientEvent, EventKind, GuildId, GuildMeta, Invite,
    Multiaddr, NetworkOptions, SignedEvent, TimelineEntry, parse_mentions, peer_id_for_author,
    timeline,
};
use ovvc_remote::{ConnectOptions, RemoteClient};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::broadcast;

/// Output that tolerates a closed pipe. `println!` panics on EPIPE, so
/// `ovvc ... | head` would abort with a backtrace; these helpers ignore the
/// write error instead, like every other Unix filter.
macro_rules! outln {
    ($($arg:tt)*) => {{
        let _ = writeln!(io::stdout(), $($arg)*);
    }};
}

macro_rules! errln {
    ($($arg:tt)*) => {{
        let _ = writeln!(io::stderr(), $($arg)*);
    }};
}

macro_rules! outp {
    ($($arg:tt)*) => {{
        let mut stdout = io::stdout();
        let _ = write!(stdout, $($arg)*);
        let _ = stdout.flush();
    }};
}

/// Render untrusted text so it cannot drive the terminal or forge a log line.
///
/// Guild, channel and member names and message bodies come from peers; a raw
/// escape sequence here would let a sender set the window title, write the
/// clipboard, clear the screen, or — with an embedded newline — impersonate
/// another user in the transcript. Stored data is validated on import, but
/// this boundary also covers older or hand-edited stores.
fn safe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || is_bidi_control(c) {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

#[derive(Debug, Parser)]
#[command(
    name = "ovvc",
    version,
    about = "A serverless, signed-event chat client"
)]
struct Cli {
    #[arg(long, global = true, env = "OVVC_DATA_DIR")]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create the local identity and data directory.
    Init,
    /// Print the local identity.
    Id,
    /// Manage guilds.
    Guild {
        #[command(subcommand)]
        command: GuildCommand,
    },
    /// Manage channels.
    Channel {
        #[command(subcommand)]
        command: ChannelCommand,
    },
    /// Send a message to a channel.
    Send {
        guild: String,
        channel: String,
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Reply to a message (event id or unique prefix). Mention members with
    /// @name or @id-prefix; they are stored as ids, not text.
    Reply {
        guild: String,
        channel: String,
        target: String,
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Edit one of your own messages (event id or unique prefix).
    Edit {
        guild: String,
        channel: String,
        target: String,
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Delete one of your own messages (event id or unique prefix).
    Delete {
        guild: String,
        channel: String,
        target: String,
    },
    /// Set the display name other members see for you in a guild.
    Profile { guild: String, name: String },
    /// Leave a guild's roster; local history stays on disk.
    Leave { guild: String },
    /// Show recent messages in a channel.
    History {
        guild: String,
        channel: String,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },
    /// Open a chat session. Add --listen/--dial for peer-to-peer mode.
    Chat {
        guild: String,
        channel: Option<String>,
        /// Listen for peers on a multiaddr. Repeatable.
        #[arg(long = "listen", value_name = "MULTIADDR")]
        listen: Vec<String>,
        /// Dial a peer multiaddr. Repeatable. Also seeds the DHT.
        #[arg(long = "dial", value_name = "MULTIADDR")]
        dial: Vec<String>,
        /// Look up an author id (hex) in the DHT and dial it. Repeatable.
        #[arg(long = "find", value_name = "AUTHOR_ID")]
        find: Vec<String>,
        /// Try to map a public port with UPnP IGD.
        #[arg(long)]
        upnp: bool,
        /// Try to map a public port with NAT-PMP.
        #[arg(long)]
        natpmp: bool,
        /// Relay multiaddr for NAT traversal and hole punching.
        #[arg(long, value_name = "MULTIADDR")]
        relay: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum GuildCommand {
    /// Create a guild with a default #general channel.
    Create { name: String },
    /// List local guilds.
    List,
    /// Show guild details.
    Show { guild: String },
    /// Create a signed invite for a guild.
    Invite {
        guild: String,
        /// Peer multiaddr to include in the invite. Repeatable.
        #[arg(long = "peer", value_name = "MULTIADDR", required = true)]
        peer: Vec<String>,
        /// Optional expiry in seconds from now.
        #[arg(long)]
        expires_in: Option<u64>,
    },
    /// Join an existing guild using a signed invite.
    Join { invite: String },
}

#[derive(Debug, Subcommand)]
enum ChannelCommand {
    /// Create a channel in a guild.
    Create { guild: String, name: String },
    /// List channels in a guild.
    List { guild: String },
}

fn main() {
    if let Err(error) = run() {
        errln!("error: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let data_dir = resolve_data_dir(&cli)?;

    match cli.command {
        Command::Init => init(&data_dir),
        Command::Id => {
            let client = open_client(&data_dir)?;
            outln!("{}", client.public_key_hex());
            outln!("short: {}", client.author_id().short());
            if let Some(peer) = peer_id_for_author(client.author_id()) {
                outln!("peer: {peer}");
            }
            Ok(())
        }
        Command::Guild { command } => guild_command(&data_dir, command),
        Command::Channel { command } => channel_command(&data_dir, command),
        Command::Send {
            guild,
            channel,
            message,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = client.find_channel(guild.id, &channel)?;
            let body = message.join(" ");
            let mentions = mentions_for(&client, guild.id, &body)?;
            let event = client.post_message_full(guild.id, channel.id, &body, None, &mentions)?;
            outln!("sent {}", event.id()?);
            Ok(())
        }
        Command::Reply {
            guild,
            channel,
            target,
            message,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = client.find_channel(guild.id, &channel)?;
            let target = resolve_message(&client, guild.id, channel.id, &target)?;
            let body = message.join(" ");
            let mentions = mentions_for(&client, guild.id, &body)?;
            let event = client.post_message_full(
                guild.id,
                channel.id,
                &body,
                Some(target.id()?),
                &mentions,
            )?;
            outln!("replied {}", event.id()?);
            Ok(())
        }
        Command::Edit {
            guild,
            channel,
            target,
            message,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = client.find_channel(guild.id, &channel)?;
            let target = resolve_message(&client, guild.id, channel.id, &target)?;
            let body = message.join(" ");
            let event = client.edit_message(guild.id, target.id()?, &body)?;
            outln!("edited {}", event.id()?);
            Ok(())
        }
        Command::Delete {
            guild,
            channel,
            target,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = client.find_channel(guild.id, &channel)?;
            let target = resolve_message(&client, guild.id, channel.id, &target)?;
            client.delete_message(guild.id, target.id()?)?;
            outln!("deleted {}", target.id()?);
            Ok(())
        }
        Command::Profile { guild, name } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            client.set_display_name(guild.id, &name)?;
            outln!("display name set to {}", safe(&name));
            Ok(())
        }
        Command::Leave { guild } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            client.leave_guild(guild.id)?;
            outln!("left guild {}", guild.id.short());
            Ok(())
        }
        Command::History {
            guild,
            channel,
            limit,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = client.find_channel(guild.id, &channel)?;
            print_history(&client, guild.id, channel.id, limit)
        }
        Command::Chat {
            guild,
            channel,
            listen,
            dial,
            find,
            upnp,
            natpmp,
            relay,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = match channel {
                Some(channel) => client.find_channel(guild.id, &channel)?,
                None => client.default_channel(guild.id)?,
            };

            if listen.is_empty() && dial.is_empty() && find.is_empty() && relay.is_none() {
                local_chat(&client, guild, channel)
            } else {
                let options = NetworkOptions {
                    listen: parse_addrs(&listen)?,
                    dial: parse_addrs(&dial)?,
                    relay: relay
                        .map(|value| {
                            value
                                .parse::<Multiaddr>()
                                .with_context(|| format!("invalid relay multiaddr: {value}"))
                        })
                        .transpose()?,
                    upnp,
                    natpmp,
                };
                let find = find
                    .iter()
                    .map(|value| {
                        value
                            .parse::<AuthorId>()
                            .with_context(|| format!("invalid author id: {value}"))
                    })
                    .collect::<Result<Vec<_>>>()?;
                tokio_runtime()?.block_on(networked_chat(
                    Arc::new(client),
                    guild,
                    channel,
                    options,
                    find,
                ))
            }
        }
    }
}

fn guild_command(data_dir: &Path, command: GuildCommand) -> Result<()> {
    let client = open_client(data_dir)?;
    match command {
        GuildCommand::Create { name } => {
            let guild = client.create_guild(&name)?;
            outln!("created guild {}", guild.id);
            outln!("name: {}", safe(&guild.name));
            for channel in client.list_channels(guild.id)? {
                outln!("default channel: #{} ({})", safe(&channel.name), channel.id);
            }
            Ok(())
        }
        GuildCommand::List => {
            let guilds = client.list_guilds()?;
            if guilds.is_empty() {
                outln!("no guilds");
                return Ok(());
            }
            for guild in guilds {
                outln!("{}  {}", guild.id.short(), safe(&guild.name));
            }
            Ok(())
        }
        GuildCommand::Show { guild } => {
            let guild = client.find_guild(&guild)?;
            print_guild(&client, &guild)
        }
        GuildCommand::Invite {
            guild,
            peer,
            expires_in,
        } => {
            let guild = client.find_guild(&guild)?;
            for address in &peer {
                let address = address
                    .parse::<Multiaddr>()
                    .with_context(|| format!("invalid peer multiaddr: {address}"))?;
                if !address.to_string().contains("/p2p/") {
                    bail!("peer multiaddr must include /p2p/<peer-id>: {address}");
                }
            }
            let invite = client.create_invite(guild.id, peer, expires_in)?;
            outln!("{}", invite.encode()?);
            Ok(())
        }
        GuildCommand::Join { invite } => {
            let invite = Invite::decode(&invite)?;
            let guild = client.join_guild(&invite, NetworkOptions::default())?;
            outln!("joined guild {} ({})", safe(&guild.name), guild.id);
            for channel in client.list_channels(guild.id)? {
                outln!("#{}  {}", safe(&channel.name), channel.id);
            }
            Ok(())
        }
    }
}

fn channel_command(data_dir: &Path, command: ChannelCommand) -> Result<()> {
    let client = open_client(data_dir)?;
    match command {
        ChannelCommand::Create { guild, name } => {
            let guild = client.find_guild(&guild)?;
            let channel = client.create_channel(guild.id, &name)?;
            outln!("created #{} ({})", safe(&channel.name), channel.id);
            Ok(())
        }
        ChannelCommand::List { guild } => {
            let guild = client.find_guild(&guild)?;
            print_channels(&client, guild.id)
        }
    }
}

fn init(data_dir: &Path) -> Result<()> {
    let existed = data_dir.join("identity.key").exists();
    // The daemon creates the identity when it opens a fresh data directory.
    // The CLI never opens the store itself, so `init` starts (or joins) the
    // daemon and reads the identity back over the socket.
    let client = RemoteClient::attach(data_dir, ConnectOptions::default())
        .with_context(|| format!("initializing data directory {}", data_dir.display()))?;

    if existed {
        outln!("already initialized");
    } else {
        outln!("initialized ovvc");
    }
    outln!("data: {}", data_dir.display());
    outln!("identity: {}", client.public_key_hex());
    Ok(())
}

fn resolve_data_dir(cli: &Cli) -> Result<PathBuf> {
    if let Some(path) = &cli.data_dir {
        return Ok(path.clone());
    }
    ProjectDirs::from("org", "ovvc", "ovvc")
        .map(|dirs| dirs.data_dir().to_path_buf())
        .context("could not determine a data directory; pass --data-dir")
}

fn open_client(data_dir: &Path) -> Result<RemoteClient> {
    let path = data_dir.join("identity.key");
    if !path.exists() {
        bail!(
            "identity not found; run `ovvc --data-dir {} init`",
            data_dir.display()
        );
    }
    RemoteClient::attach(data_dir, ConnectOptions::default())
        .context("attaching to the local daemon")
}

fn tokio_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("creating async runtime")
}

fn print_guild(client: &RemoteClient, guild: &GuildMeta) -> Result<()> {
    outln!("{}", safe(&guild.name));
    outln!("id: {}", guild.id);
    outln!("founder: {}", guild.founder.short());
    outln!("created: {}", format_time(guild.created_at));
    outln!();
    print_channels(client, guild.id)?;
    outln!();
    let members = client.list_members(guild.id)?;
    if members.is_empty() {
        outln!("members: none");
    } else {
        outln!("members:");
        for member in members {
            outln!(
                "  {}  {}",
                member.author.short(),
                safe(&member.display_name)
            );
        }
    }
    Ok(())
}

fn print_channels(client: &RemoteClient, guild_id: GuildId) -> Result<()> {
    let channels = client.list_channels(guild_id)?;
    if channels.is_empty() {
        outln!("no channels");
        return Ok(());
    }
    for channel in channels {
        outln!("  #{}  {}", safe(&channel.name), channel.id);
    }
    Ok(())
}

fn print_history(
    client: &RemoteClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    limit: usize,
) -> Result<()> {
    let events = client.history(guild_id, channel_id, limit)?;
    let entries = timeline(&events)?;
    let mut printed = 0usize;
    for entry in &entries {
        match entry {
            TimelineEntry::Message { .. } | TimelineEntry::Deleted { .. } => {
                print_timeline_entry(entry);
                printed += 1;
            }
            TimelineEntry::Other(_) => {}
        }
    }
    if printed == 0 {
        outln!("no messages");
    }
    Ok(())
}

fn print_timeline_entry(entry: &TimelineEntry<'_>) {
    match entry {
        TimelineEntry::Message {
            event,
            body,
            edited,
            reply_to,
            mentions,
            reactions,
        } => {
            if let Some(reply) = reply_to {
                match &reply.body {
                    Some(target_body) => outln!(
                        "    replying to {}: {}",
                        reply.event.body.author.short(),
                        safe(&preview(target_body, 60))
                    ),
                    None => outln!(
                        "    replying to {}: <message deleted>",
                        reply.event.body.author.short()
                    ),
                }
            }
            let edited = if *edited { " (edited)" } else { "" };
            let mentioned = if !mentions.is_empty() {
                format!(" (+{} mentioned)", mentions.len())
            } else {
                String::new()
            };
            let reacted = if reactions.is_empty() {
                String::new()
            } else {
                let summary: Vec<String> = reactions
                    .iter()
                    .map(|reaction| format!("{} x{}", reaction.emoji, reaction.authors.len()))
                    .collect();
                format!(" [{}]", summary.join(" "))
            };
            outln!(
                "[{}] {} {}: {}{edited}{mentioned}{reacted}",
                format_time(event.body.timestamp),
                message_id(event),
                event.body.author.short(),
                safe(body)
            );
        }
        TimelineEntry::Deleted { event } => {
            outln!(
                "[{}] {} {}: <message deleted>",
                format_time(event.body.timestamp),
                message_id(event),
                event.body.author.short()
            );
        }
        TimelineEntry::Other(_) => {}
    }
}

fn print_message(event: &SignedEvent) {
    let Some(body) = event.body.kind.message_body() else {
        return;
    };
    let mentioned = if event.body.kind.mentions().is_empty() {
        String::new()
    } else {
        format!(" (+{} mentioned)", event.body.kind.mentions().len())
    };
    outln!(
        "[{}] {} {}: {}{mentioned}",
        format_time(event.body.timestamp),
        message_id(event),
        event.body.author.short(),
        safe(body)
    );
}

/// Resolve `@name` / `@id-prefix` tokens in `text` against the guild roster.
fn mentions_for(client: &RemoteClient, guild_id: GuildId, text: &str) -> Result<Vec<AuthorId>> {
    if !text.contains('@') {
        return Ok(Vec::new());
    }
    Ok(parse_mentions(text, &client.list_members(guild_id)?))
}

/// The short event id shown in history, so `/reply`, `/edit` and `/delete`
/// can address a message without a separate lookup command.
fn message_id(event: &SignedEvent) -> String {
    event
        .id()
        .map(|id| id.short())
        .unwrap_or_else(|_| "????????".to_string())
}

fn preview(text: &str, width: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    if flattened.chars().count() <= width {
        return flattened;
    }
    let mut out: String = flattened.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Resolve a message by full event id or unique hex prefix within a channel's
/// recent history.
fn resolve_message(
    client: &RemoteClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    needle: &str,
) -> Result<SignedEvent> {
    let needle = needle.trim();
    // The default page is small; edits and deletes are typically aimed at
    // something recent, so look back further than the history view shows.
    let events = client.history(guild_id, channel_id, 1000)?;
    let matches: Vec<_> = events
        .into_iter()
        .filter(|event| event.body.kind.is_message())
        .filter(|event| {
            event
                .id()
                .map(|id| id.to_hex().starts_with(needle))
                .unwrap_or(false)
        })
        .collect();
    match matches.len() {
        0 => bail!("no message with id '{needle}' in this channel"),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => bail!("message id '{needle}' is ambiguous"),
    }
}

fn chat_edit(
    client: &RemoteClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    args: &str,
) -> Result<SignedEvent> {
    let Some((target, body)) = args.split_once(' ') else {
        bail!("usage: /edit <message-id> <new text>");
    };
    let target = resolve_message(client, guild_id, channel_id, target)?;
    Ok(client.edit_message(guild_id, target.id()?, body.trim())?)
}

fn chat_reply(
    client: &RemoteClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    args: &str,
) -> Result<SignedEvent> {
    let Some((target, body)) = args.split_once(' ') else {
        bail!("usage: /reply <message-id> <text>");
    };
    let body = body.trim();
    if body.is_empty() {
        bail!("usage: /reply <message-id> <text>");
    }
    let target = resolve_message(client, guild_id, channel_id, target)?;
    let mentions = mentions_for(client, guild_id, body)?;
    Ok(client.post_message_full(guild_id, channel_id, body, Some(target.id()?), &mentions)?)
}

fn chat_delete(
    client: &RemoteClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    args: &str,
) -> Result<()> {
    let target = args.trim();
    if target.is_empty() {
        bail!("usage: /delete <message-id>");
    }
    let target = resolve_message(client, guild_id, channel_id, target)?;
    client.delete_message(guild_id, target.id()?)?;
    Ok(())
}

fn local_chat(client: &RemoteClient, guild: GuildMeta, mut channel: ChannelMeta) -> Result<()> {
    outln!("{} / #{}", safe(&guild.name), safe(&channel.name));
    outln!("local mode; type /help for commands, /quit to exit");
    print_history(client, guild.id, channel.id, 50)?;

    let stdin = io::stdin();
    let mut line = String::new();
    loop {
        outp!("> ");
        io::stdout().flush()?;
        line.clear();
        if stdin.read_line(&mut line)? == 0 {
            outln!();
            break;
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        match input {
            "/quit" | "/exit" => break,
            "/help" => print_help(),
            "/channels" => print_channel_list(client, guild.id, &channel)?,
            "/members" => print_members(client, guild.id)?,
            _ if input.starts_with("/name ") => {
                let name = input["/name ".len()..].trim();
                match client.set_display_name(guild.id, name) {
                    Ok(()) => outln!("display name set to {}", safe(name)),
                    Err(error) => errln!("error: {error:#}"),
                }
            }
            "/history" => print_history(client, guild.id, channel.id, 50)?,
            _ if input.starts_with("/channel ") => {
                let name = input["/channel ".len()..].trim();
                match client.find_channel(guild.id, name) {
                    Ok(next) => {
                        channel = next;
                        outln!("switched to #{}", safe(&channel.name));
                    }
                    Err(error) => errln!("error: {error}"),
                }
            }
            _ if input.starts_with("/reply ") => {
                match chat_reply(client, guild.id, channel.id, &input["/reply ".len()..]) {
                    Ok(event) => print_message(&event),
                    Err(error) => errln!("error: {error:#}"),
                }
            }
            _ if input.starts_with("/edit ") => {
                match chat_edit(client, guild.id, channel.id, &input["/edit ".len()..]) {
                    Ok(event) => outln!("edited {}", event.id()?),
                    Err(error) => errln!("error: {error:#}"),
                }
            }
            _ if input.starts_with("/delete ") => {
                match chat_delete(client, guild.id, channel.id, &input["/delete ".len()..]) {
                    Ok(()) => outln!("message deleted"),
                    Err(error) => errln!("error: {error:#}"),
                }
            }
            _ if input.starts_with('/') => {
                errln!("unknown command; type /help");
            }
            _ => {
                let mentions = mentions_for(client, guild.id, input)?;
                let event =
                    client.post_message_full(guild.id, channel.id, input, None, &mentions)?;
                print_message(&event);
            }
        }
    }

    Ok(())
}

enum ChatAction {
    Continue,
    Quit,
    Switch(ChannelMeta),
    Send(SignedEvent),
}

fn handle_chat_input(
    client: &RemoteClient,
    guild_id: GuildId,
    channel: &ChannelMeta,
    input: &str,
) -> Result<ChatAction> {
    match input {
        "/quit" | "/exit" => Ok(ChatAction::Quit),
        "/help" => {
            print_help();
            outln!("/find <author-id>  look up a peer in the DHT and dial it");
            Ok(ChatAction::Continue)
        }
        "/channels" => {
            print_channel_list(client, guild_id, channel)?;
            Ok(ChatAction::Continue)
        }
        "/members" => {
            print_members(client, guild_id)?;
            Ok(ChatAction::Continue)
        }
        _ if input.starts_with("/name ") => {
            let name = input["/name ".len()..].trim();
            match client.set_display_name(guild_id, name) {
                Ok(()) => outln!("display name set to {}", safe(name)),
                Err(error) => errln!("error: {error:#}"),
            }
            Ok(ChatAction::Continue)
        }
        "/history" => {
            print_history(client, guild_id, channel.id, 50)?;
            Ok(ChatAction::Continue)
        }
        _ if input.starts_with("/channel ") => {
            let name = input["/channel ".len()..].trim();
            let next = client.find_channel(guild_id, name)?;
            outln!("switched to #{}", safe(&next.name));
            Ok(ChatAction::Switch(next))
        }
        _ if input.starts_with("/reply ") => {
            match chat_reply(client, guild_id, channel.id, &input["/reply ".len()..]) {
                Ok(event) => outln!("replied {}", event.id()?),
                Err(error) => errln!("error: {error:#}"),
            }
            Ok(ChatAction::Continue)
        }
        _ if input.starts_with("/edit ") => {
            match chat_edit(client, guild_id, channel.id, &input["/edit ".len()..]) {
                Ok(event) => outln!("edited {}", event.id()?),
                Err(error) => errln!("error: {error:#}"),
            }
            Ok(ChatAction::Continue)
        }
        _ if input.starts_with("/delete ") => {
            match chat_delete(client, guild_id, channel.id, &input["/delete ".len()..]) {
                Ok(()) => outln!("message deleted"),
                Err(error) => errln!("error: {error:#}"),
            }
            Ok(ChatAction::Continue)
        }
        _ if input.starts_with('/') => {
            errln!("unknown command; type /help");
            Ok(ChatAction::Continue)
        }
        _ => {
            let mentions = mentions_for(client, guild_id, input)?;
            let event = client.post_message_full(guild_id, channel.id, input, None, &mentions)?;
            Ok(ChatAction::Send(event))
        }
    }
}

fn print_members(client: &RemoteClient, guild_id: GuildId) -> Result<()> {
    let members = client.list_members(guild_id)?;
    if members.is_empty() {
        outln!("no members");
        return Ok(());
    }
    for member in members {
        outln!(
            "  {}  {}",
            safe(&member.display_name),
            member.author.short()
        );
    }
    Ok(())
}

fn print_help() {
    outln!("/channels          list channels");
    outln!("/channel <name>    switch channel");
    outln!("/members           list guild members");
    outln!("/name <name>       set your display name (for @mentions)");
    outln!("/history           show recent messages");
    outln!("/reply <id> <text> reply to a message");
    outln!("/edit <id> <text>  edit one of your messages");
    outln!("/delete <id>       delete one of your messages");
    outln!("/quit              exit");
}

fn print_channel_list(
    client: &RemoteClient,
    guild_id: GuildId,
    current: &ChannelMeta,
) -> Result<()> {
    for candidate in client.list_channels(guild_id)? {
        let marker = if candidate.id == current.id { "*" } else { " " };
        outln!(
            "{marker} #{}  {}",
            safe(&candidate.name),
            candidate.id.short()
        );
    }
    Ok(())
}

async fn networked_chat(
    client: Arc<RemoteClient>,
    guild: GuildMeta,
    mut channel: ChannelMeta,
    options: NetworkOptions,
    find: Vec<AuthorId>,
) -> Result<()> {
    let mut events = client.subscribe();
    // A previous frontend may have been killed before it could disconnect, so
    // start from a clean network state and honour this session's listen
    // addresses rather than reusing a stale node.
    client.disconnect(guild.id);
    client.connect_async(guild.id, options).await?;

    outln!("{} / #{}", safe(&guild.name), safe(&channel.name));
    if let Some(peer_id) = client.peer_id(guild.id) {
        outln!("peer id: {peer_id}");
    }
    outln!("p2p mode; mDNS + Kademlia discovery active, type /help for commands");
    for author in find {
        client.lookup(guild.id, author)?;
    }
    print_history(&client, guild.id, channel.id, 50)?;

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(error) => return Err(error.into()),
                };
                let input = line.trim();
                if input.is_empty() {
                    continue;
                }
                if let Some(value) = input.strip_prefix("/find ") {
                    match value.trim().parse::<AuthorId>() {
                        Ok(author) => {
                            if let Err(error) = client.lookup(guild.id, author) {
                                errln!("error: {error}");
                            }
                        }
                        Err(error) => errln!("error: {error}"),
                    }
                    continue;
                }
                match handle_chat_input(&client, guild.id, &channel, input) {
                    Ok(ChatAction::Continue) => {}
                    Ok(ChatAction::Quit) => break,
                    Ok(ChatAction::Switch(next)) => {
                        channel = next;
                    }
                    Ok(ChatAction::Send(event)) => {
                        print_message(&event);
                    }
                    Err(error) => errln!("error: {error:#}"),
                }
            }
            event = events.recv() => {
                match event {
                    Ok(ClientEvent::Listening { address, .. }) => {
                        if let Some(peer_id) = client.peer_id(guild.id) {
                            print_listen(&address, peer_id);
                        }
                    }
                    Ok(ClientEvent::ExternalAddr { address, .. }) => {
                        outln!("external address: {}", safe(&address.to_string()));
                    }
                    Ok(ClientEvent::ExternalAddrRemoved { address, .. }) => {
                        outln!("external address expired: {}", safe(&address.to_string()));
                    }
                    Ok(ClientEvent::PeerConnected { peer, .. }) => outln!("peer connected: {peer}"),
                    Ok(ClientEvent::PeerDisconnected { peer, .. }) => {
                        outln!("peer disconnected: {peer}");
                    }
                    Ok(ClientEvent::HolePunch { peer, success, .. }) => {
                        if success {
                            outln!("direct connection upgraded with {peer}");
                        } else {
                            outln!("direct connection attempt with {peer} failed; staying on relay");
                        }
                    }
                    Ok(ClientEvent::Synced { peer, .. }) => outln!("synced with {peer}"),
                    Ok(ClientEvent::LookingUp { author, .. }) => {
                        outln!("looking up {} in the DHT", author.short());
                    }
                    Ok(ClientEvent::PeerFound { author, addresses, .. }) => {
                        outln!(
                            "found {} ({} announced address(es)); dialing",
                            author.short(),
                            addresses.len()
                        );
                    }
                    Ok(ClientEvent::LookupFailed { author, reason, .. }) => {
                        errln!("lookup for {} failed: {}", author.short(), safe(&reason));
                    }
                    Ok(ClientEvent::Event { event, .. }) => {
                        if event.body.channel_id == Some(channel.id)
                            && event.body.author != client.author_id()
                        {
                            match &event.body.kind {
                                EventKind::Message { .. } | EventKind::MessageV2 { .. } => {
                                    print_message(&event);
                                    if event.body.kind.mentions_author(client.author_id()) {
                                        // Terminal bell plus a line that cannot
                                        // be mistaken for the message itself.
                                        outp!("\x07");
                                        outln!(
                                            "*** {} mentioned you ***",
                                            event.body.author.short()
                                        );
                                    }
                                }
                                EventKind::MessageEdited { .. } => outln!(
                                    "{} edited a message; /history to refresh",
                                    event.body.author.short()
                                ),
                                EventKind::MessageDeleted { .. } => outln!(
                                    "{} deleted a message; /history to refresh",
                                    event.body.author.short()
                                ),
                                _ => {}
                            }
                        }
                    }
                    Ok(ClientEvent::Error { message, .. }) => errln!("network: {}", safe(&message)),
                    Ok(ClientEvent::Control { .. }) => {}
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        errln!("network events skipped: {skipped}");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    client.disconnect(guild.id);
    Ok(())
}

fn print_listen(address: &Multiaddr, peer_id: ovvc_client::PeerId) {
    let text = address.to_string();
    outln!("listening: {text}");
    let dialable = if let Some(rest) = text.strip_prefix("/ip4/0.0.0.0/") {
        format!("/ip4/127.0.0.1/{rest}")
    } else if let Some(rest) = text.strip_prefix("/ip6/::/") {
        format!("/ip6/::1/{rest}")
    } else {
        text
    };
    outln!("dial: {dialable}/p2p/{peer_id}");
}

fn parse_addrs(values: &[String]) -> Result<Vec<Multiaddr>> {
    values
        .iter()
        .map(|value| {
            value
                .parse::<Multiaddr>()
                .with_context(|| format!("invalid multiaddr: {value}"))
        })
        .collect()
}

fn format_time(timestamp: u64) -> String {
    OffsetDateTime::from_unix_timestamp(timestamp as i64)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .unwrap_or_else(|| timestamp.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_escapes_terminal_commands_and_line_breaks() {
        assert_eq!(
            safe("hi\x1b]0;title\x07\nthere"),
            "hi\\u{1b}]0;title\\u{7}\\nthere"
        );
        assert_eq!(safe("a\u{202e}b"), "a\\u{202e}b");
        assert_eq!(safe("plain text"), "plain text");
    }
}
