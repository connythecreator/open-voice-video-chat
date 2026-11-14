use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use directories::ProjectDirs;
use ovvc_client::{
    Attachment, AttachmentId, AuthorId, ChannelId, ChannelMeta, ClientEvent, EventKind, GuildId,
    GuildMeta, Invite, MAX_ATTACHMENT_BYTES, MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINKS,
    MAX_PROFILE_LINK_BYTES, MAX_PROFILE_PRONOUNS_BYTES, MemberProfile, Multiaddr, NetworkOptions,
    SignedEvent, TimelineEntry, direct_guild_id, hash_bytes, human_size, parse_mentions,
    peer_id_for_author, timeline,
};
use ovvc_control::PresenceStatus;
use ovvc_remote::{ConnectOptions, RemoteClient};
use ovvc_theme::{Preset, Theme};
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
    /// Manage communes.
    #[command(visible_alias = "commune")]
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
    /// Show one member's profile, counts and activity.
    Member {
        guild: String,
        /// Display name, full author id, or a unique prefix.
        member: String,
    },
    /// Set the display name other members see for you in a commune, and
    /// optionally the rest of your profile.
    Profile {
        guild: String,
        name: String,
        /// About text, one paragraph; an empty value clears it.
        #[arg(long, value_name = "TEXT")]
        about: Option<String>,
        /// Pronouns; an empty value clears them.
        #[arg(long, value_name = "TEXT")]
        pronouns: Option<String>,
        /// An http(s) link. Repeatable, up to five; omit to keep the current
        /// links.
        #[arg(long = "link", value_name = "URL")]
        link: Vec<String>,
    },
    /// Open or reuse a direct conversation with a commune member.
    Dm { guild: String, member: String },
    /// List direct conversations.
    Dms,
    /// Leave a commune's roster; local history stays on disk.
    Leave { guild: String },
    /// Show recent messages in a channel.
    History {
        guild: String,
        channel: String,
        #[arg(short, long, default_value_t = 50)]
        limit: usize,
    },
    /// Search a commune's message history.
    Search {
        guild: String,
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        #[arg(short, long, default_value_t = 20)]
        limit: usize,
    },
    /// Set your presence in a commune. Presence expires after 60 seconds unless
    /// something keeps refreshing it, so --hold stays online for a while.
    Presence {
        guild: String,
        /// online, away, dnd or offline.
        status: String,
        /// Keep refreshing for this many seconds, up to an hour. 0 sets it once.
        #[arg(long, default_value_t = 0)]
        hold: u64,
    },
    /// Show or choose the theme preset written to theme.toml.
    Theme {
        /// phosphor, amber, ice or paper. Omit to print the current setting.
        preset: Option<String>,
        #[arg(long)]
        list: bool,
    },
    /// Send a file as an attachment.
    Attach {
        guild: String,
        channel: String,
        path: PathBuf,
        #[arg(num_args = 0..)]
        caption: Vec<String>,
    },
    /// Fetch an attachment into the local filesystem.
    Download {
        guild: String,
        /// Attachment id hex, an id prefix, or the file name shown in history.
        attachment: String,
        /// Channel to resolve a prefix or name in. Defaults to every channel.
        #[arg(long)]
        channel: Option<String>,
        /// Where to write the file. Defaults to its announced name in the
        /// current directory.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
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
    /// Create a commune with a default #general channel.
    Create { name: String },
    /// List local communes.
    List,
    /// Show commune details.
    Show { guild: String },
    /// Create a signed invite for a commune.
    Invite {
        guild: String,
        /// Peer multiaddr to include in the invite. Repeatable.
        #[arg(long = "peer", value_name = "MULTIADDR", required = true)]
        peer: Vec<String>,
        /// Optional expiry in seconds from now.
        #[arg(long)]
        expires_in: Option<u64>,
    },
    /// Join an existing commune using a signed invite.
    Join { invite: String },
}

#[derive(Debug, Subcommand)]
enum ChannelCommand {
    /// Create a channel in a commune.
    Create { guild: String, name: String },
    /// List channels in a commune.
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
        Command::Member { guild, member } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let author = resolve_member(&client, guild.id, &member)?;
            let profile = client.member_profile(guild.id, author)?;
            for line in profile_lines(&profile, client.author_id()) {
                outln!("{line}");
            }
            Ok(())
        }
        Command::Profile {
            guild,
            name,
            about,
            pronouns,
            link,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let touched = about.is_some() || pronouns.is_some() || !link.is_empty();
            // A member that has just joined may not be on the local roster
            // yet. Naming them is the event that adds the row, so the existing
            // positional-only form must not require a profile first. With
            // flags, missing fields inherit from the current profile when one
            // exists and stay empty otherwise.
            let current = if touched {
                client
                    .member_profile(guild.id, client.author_id())
                    .ok()
            } else {
                None
            };
            let about = about.unwrap_or_else(|| {
                current
                    .as_ref()
                    .map(|profile| profile.about.clone())
                    .unwrap_or_default()
            });
            let pronouns = pronouns.unwrap_or_else(|| {
                current
                    .as_ref()
                    .map(|profile| profile.pronouns.clone())
                    .unwrap_or_default()
            });
            let links = if link.is_empty() {
                current.map(|profile| profile.links).unwrap_or_default()
            } else {
                link
            };
            // Validate the complete profile before the first write, so a bad
            // flag cannot leave the display name changed and the profile not.
            if touched {
                validate_profile_fields(&about, &pronouns, &links)?;
            }
            client.set_display_name(guild.id, &name)?;
            outln!("display name set to {}", safe(&name));
            if touched {
                client.set_profile(guild.id, &about, &pronouns, &links)?;
                outln!(
                    "profile updated: about {} byte(s), pronouns {}, {} link(s)",
                    about.len(),
                    if pronouns.is_empty() {
                        "none".to_string()
                    } else {
                        safe(&pronouns)
                    },
                    links.len()
                );
            }
            Ok(())
        }
        Command::Dm { guild, member } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let peer = resolve_member(&client, guild.id, &member)?;
            if peer == client.author_id() {
                bail!("cannot open a direct message with yourself");
            }
            let peer_name = member_name(&client, guild.id, peer)?;
            let dm_id = direct_guild_id(&client.author_id(), &peer);
            // `open_direct_message` is idempotent, but checking first lets the
            // command say plainly that it reused the conversation.
            if let Some(existing) = client.get_guild(dm_id)? {
                outln!("direct message with {} already exists", safe(&peer_name));
                outln!("id: {}", existing.id);
                outln!("name: {}", safe(&existing.name));
                return Ok(());
            }
            // The other side may have opened this conversation already: its
            // announcement is in the commune, but the deterministic DM guild
            // itself has not synced yet. Treat it as existing and leave the
            // guild to the normal sync path. Calling `open_direct_message`
            // here would create a second founder for the same id.
            if let Some(existing) = client
                .list_direct_messages()?
                .into_iter()
                .find(|conversation| conversation.guild.id == dm_id)
            {
                outln!(
                    "direct message with {} already exists",
                    safe(&existing.peer.display_name)
                );
                outln!("id: {}", dm_id);
                outln!("name: {}", safe(&existing.guild.name));
                return Ok(());
            }
            let dm = client.open_direct_message(guild.id, peer)?;
            outln!("opened direct message with {}", safe(&peer_name));
            outln!("id: {}", dm.id);
            outln!("name: {}", safe(&dm.name));
            Ok(())
        }
        Command::Dms => {
            let client = open_client(&data_dir)?;
            let conversations = client.list_direct_messages()?;
            if conversations.is_empty() {
                outln!("no direct messages");
                return Ok(());
            }
            for conversation in conversations {
                outln!(
                    "{}  dm:{}  <{}>",
                    conversation.guild.id.short(),
                    safe(&conversation.peer.display_name),
                    conversation.peer.author.short()
                );
            }
            Ok(())
        }
        Command::Leave { guild } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            client.leave_guild(guild.id)?;
            outln!("left commune {}", guild.id.short());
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
        Command::Search {
            guild,
            query,
            limit,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let query = query.join(" ");
            let hits = client.search(guild.id, &query, limit)?;
            if hits.is_empty() {
                outln!("no matches");
                return Ok(());
            }
            let channels = client.list_channel_views(guild.id)?;
            for hit in &hits {
                let channel = channels
                    .iter()
                    .find(|channel| channel.id == hit.channel_id)
                    .map(|channel| format!("{}{}", channel.kind.glyph(), safe(&channel.name)))
                    .unwrap_or_else(|| hit.channel_id.short());
                outln!(
                    "{}  {}  <{}>  {}",
                    message_id(&hit.event),
                    channel,
                    hit.event.body.author.short(),
                    safe(&preview(&hit.body, 120))
                );
            }
            Ok(())
        }
        Command::Presence {
            guild,
            status,
            hold,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let Some(status) = presence_from_name(&status) else {
                bail!("unknown presence {status:?}; try online, away, dnd or offline");
            };
            client.set_presence(guild.id, status)?;
            if hold == 0 || status == PresenceStatus::Offline {
                outln!(
                    "presence {} (visible for up to 60 seconds unless refreshed)",
                    presence_name(status)
                );
                return Ok(());
            }
            outln!(
                "presence {} for {}s; ctrl-c stops refreshing",
                presence_name(status),
                hold.min(MAX_PRESENCE_HOLD_SECS)
            );
            if hold > MAX_PRESENCE_HOLD_SECS {
                outln!(
                    "  holding for at most {}s, the longest refresh this command supports",
                    MAX_PRESENCE_HOLD_SECS
                );
            }
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs(hold.min(MAX_PRESENCE_HOLD_SECS));
            let mut refresh_error = None;
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(std::time::Duration::from_secs(20)));
                if std::time::Instant::now() >= deadline {
                    break;
                }
                if let Err(error) = client.set_presence(guild.id, status) {
                    refresh_error = Some(error);
                    break;
                }
            }
            // The frame expires on its own after a minute, but clearing it now
            // means a peer does not show this author online after the hold ran
            // out. That matters most after a failed refresh, when the frame is
            // the only thing still saying otherwise.
            let cleared = client.set_presence(guild.id, PresenceStatus::Offline);
            if let Some(error) = refresh_error {
                return Err(anyhow::Error::new(error).context("refreshing presence"));
            }
            cleared.context("clearing presence")?;
            outln!("presence offline");
            Ok(())
        }
        Command::Theme { preset, list } => theme_command(preset, list),
        Command::Attach {
            guild,
            channel,
            path,
            caption,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let channel = client.find_channel(guild.id, &channel)?;
            let metadata =
                std::fs::metadata(&path).with_context(|| format!("reading {}", path.display()))?;
            if !metadata.is_file() {
                bail!("{} is not a regular file", path.display());
            }
            if metadata.len() > MAX_ATTACHMENT_BYTES {
                bail!(
                    "{} is {}, over the {} limit",
                    path.display(),
                    human_size(metadata.len()),
                    human_size(MAX_ATTACHMENT_BYTES)
                );
            }
            let bytes =
                std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
                bail!(
                    "{} grew past the {} limit while it was being read",
                    path.display(),
                    human_size(MAX_ATTACHMENT_BYTES)
                );
            }
            let attachment = ovvc_core::attachment_for_file(&path, &bytes)?;
            let stored = client.put_blob(&bytes)?;
            if stored != attachment.hash {
                bail!(
                    "the daemon stored the file as {stored}, expected {}",
                    attachment.hash
                );
            }
            let body = caption.join(" ");
            let mentions = mentions_for(&client, guild.id, &body)?;
            let event = client.post_message_rich(
                guild.id,
                channel.id,
                &body,
                None,
                &mentions,
                std::slice::from_ref(&attachment),
            )?;
            outln!("sent {} with {}", event.id()?, safe(&attachment.name));
            outln!(
                "  {}  {}  {}",
                human_size(attachment.size),
                attachment.mime,
                attachment.hash
            );
            Ok(())
        }
        Command::Download {
            guild,
            attachment,
            channel,
            out,
        } => {
            let client = open_client(&data_dir)?;
            let guild = client.find_guild(&guild)?;
            let attachment =
                resolve_attachment(&client, guild.id, &attachment, channel.as_deref())?;
            let bytes = client.fetch_blob(guild.id, attachment.hash)?;
            if hash_bytes(&bytes) != attachment.hash {
                bail!(
                    "the bytes the daemon returned do not match {}",
                    attachment.hash
                );
            }
            let target = out.unwrap_or_else(|| PathBuf::from(safe_download_name(&attachment.name)));
            if let Some(parent) = target.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            // `create_new` refuses an existing file and creates the new one in
            // the same step, so two downloads racing for one name cannot both
            // win, and a partial write is removed instead of looking complete.
            let mut file = match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    bail!(
                        "{} already exists; pass --out to write somewhere else",
                        target.display()
                    );
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("creating {}", target.display()));
                }
            };
            if let Err(error) = file.write_all(&bytes) {
                drop(file);
                let _ = std::fs::remove_file(&target);
                return Err(error).with_context(|| format!("writing {}", target.display()));
            }
            outln!(
                "saved {} ({}) to {}",
                safe(&attachment.name),
                human_size(bytes.len() as u64),
                target.display()
            );
            Ok(())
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
            outln!("created commune {}", guild.id);
            outln!("name: {}", safe(&guild.name));
            for channel in client.list_channels(guild.id)? {
                outln!("default channel: #{} ({})", safe(&channel.name), channel.id);
            }
            Ok(())
        }
        GuildCommand::List => {
            let guilds = client.list_guilds()?;
            if guilds.is_empty() {
                outln!("no communes");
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
            outln!("joined commune {} ({})", safe(&guild.name), guild.id);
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

/// Resolve a member by display name, full author id or unique id prefix.
///
/// A name match wins over an id prefix, and ambiguity is an error rather than
/// a guess, because naming the wrong person changes whose profile is shown or
/// which conversation is opened.
fn resolve_member(client: &RemoteClient, guild_id: GuildId, needle: &str) -> Result<AuthorId> {
    let needle = needle.trim();
    if needle.is_empty() {
        bail!("no member given");
    }
    let members = client.list_members(guild_id)?;
    let by_name: Vec<_> = members
        .iter()
        .filter(|member| member.display_name.eq_ignore_ascii_case(needle))
        .collect();
    match by_name.len() {
        1 => return Ok(by_name[0].author),
        0 => {}
        count => bail!("{needle} matches {count} members by name; give an author id"),
    }
    let prefix = needle.to_ascii_lowercase();
    let by_id: Vec<_> = members
        .iter()
        .filter(|member| member.author.to_string().to_ascii_lowercase().starts_with(&prefix))
        .collect();
    match by_id.len() {
        1 => Ok(by_id[0].author),
        0 => bail!("no member matches {needle}"),
        count => bail!("{needle} matches {count} members; give more of the author id"),
    }
}

fn member_name(client: &RemoteClient, guild_id: GuildId, author: AuthorId) -> Result<String> {
    Ok(client
        .list_members(guild_id)?
        .into_iter()
        .find(|member| member.author == author)
        .map(|member| member.display_name)
        .unwrap_or_else(|| author.short()))
}

/// Validate the same profile limits the store enforces, before writing.
fn validate_profile_fields(about: &str, pronouns: &str, links: &[String]) -> Result<()> {
    if about.len() > MAX_PROFILE_ABOUT_BYTES {
        bail!(
            "about is {} bytes; the limit is {MAX_PROFILE_ABOUT_BYTES}",
            about.len()
        );
    }
    if pronouns.len() > MAX_PROFILE_PRONOUNS_BYTES {
        bail!(
            "pronouns are {} bytes; the limit is {MAX_PROFILE_PRONOUNS_BYTES}",
            pronouns.len()
        );
    }
    if links.len() > MAX_PROFILE_LINKS {
        bail!(
            "{} links given; a profile carries at most {MAX_PROFILE_LINKS}",
            links.len()
        );
    }
    for link in links {
        if link.len() > MAX_PROFILE_LINK_BYTES {
            bail!(
                "a profile link is {} bytes; the limit is {MAX_PROFILE_LINK_BYTES}",
                link.len()
            );
        }
        if !(link.starts_with("http://") || link.starts_with("https://")) {
            bail!("profile link {} is not an http(s) URL", safe(link));
        }
    }
    Ok(())
}

/// The lines `ovvc member` prints. Kept separate so the formatting is tested
/// without a daemon.
fn profile_lines(profile: &MemberProfile, me: AuthorId) -> Vec<String> {
    let mut lines = vec![
        format!("name:       {}", safe(&profile.display_name)),
        format!("author:     {}", profile.author.short()),
        format!("commune:    {}", profile.guild_id.short()),
        format!("joined:     {}", format_time(profile.joined_at)),
        format!("messages:   {}", profile.message_count),
        format!("activity:   {}", format_time(profile.last_activity)),
        format!("you:        {}", if profile.author == me { "yes" } else { "no" }),
        format!(
            "pronouns:   {}",
            if profile.pronouns.is_empty() {
                "(none)".to_string()
            } else {
                safe(&profile.pronouns)
            }
        ),
        "about:".to_string(),
    ];
    if profile.about.trim().is_empty() {
        lines.push("  (not set)".to_string());
    } else {
        lines.extend(profile.about.lines().map(|line| format!("  {}", safe(line))));
    }
    lines.push("links:".to_string());
    if profile.links.is_empty() {
        lines.push("  (none)".to_string());
    } else {
        lines.extend(profile.links.iter().map(|link| format!("  {}", safe(link))));
    }
    lines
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
            for attachment in event.body.kind.attachments() {
                outln!(
                    "    file: {} ({}, {}, {})",
                    safe(&attachment.name),
                    attachment.mime,
                    readable_size(attachment.size),
                    attachment.hash.short()
                );
            }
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
    for attachment in event.body.kind.attachments() {
        outln!(
            "    file: {} ({}, {})",
            safe(&attachment.name),
            attachment.mime,
            readable_size(attachment.size)
        );
    }
}

/// Human readable file size for a CLI attachment line, shared with the other
/// frontends.
fn readable_size(bytes: u64) -> String {
    human_size(bytes)
}

/// Resolve `@name` / `@id-prefix` tokens in `text` against the guild roster.
fn mentions_for(client: &RemoteClient, guild_id: GuildId, text: &str) -> Result<Vec<AuthorId>> {
    if !text.contains('@') {
        return Ok(Vec::new());
    }
    Ok(parse_mentions(text, &client.list_members(guild_id)?))
}

/// The longest `presence --hold` this command accepts, so a typo cannot pin a
/// presence for days.
const MAX_PRESENCE_HOLD_SECS: u64 = 3600;

fn presence_from_name(name: &str) -> Option<PresenceStatus> {
    match name.trim().to_lowercase().as_str() {
        "online" => Some(PresenceStatus::Online),
        "away" => Some(PresenceStatus::Away),
        "dnd" | "busy" | "do-not-disturb" => Some(PresenceStatus::DoNotDisturb),
        "offline" | "invisible" => Some(PresenceStatus::Offline),
        _ => None,
    }
}

fn presence_name(status: PresenceStatus) -> &'static str {
    match status {
        PresenceStatus::Online => "online",
        PresenceStatus::Away => "away",
        PresenceStatus::DoNotDisturb => "dnd",
        PresenceStatus::Offline => "offline",
    }
}

fn theme_command(preset: Option<String>, list: bool) -> Result<()> {
    let active = match active_theme_preset() {
        Ok(active) => active,
        Err(error) => {
            errln!("warning: {error}");
            None
        }
    };
    if list {
        for candidate in Preset::all().iter().copied() {
            let marker = if Some(candidate) == active { "*" } else { " " };
            outln!(
                "{marker} {:<9} {:<9} {}",
                candidate.name(),
                candidate.label(),
                candidate.description()
            );
        }
        match ovvc_theme::theme_path() {
            Some(path) => outln!("file: {}", path.display()),
            None => outln!("no config directory; set OVVC_THEME to choose a file"),
        }
        return Ok(());
    }
    match preset {
        Some(name) => {
            let Some(preset) = Preset::from_name(&name) else {
                bail!("unknown theme preset {name:?}; try phosphor, amber, ice or paper");
            };
            let path = ovvc_theme::save_preset(preset)?;
            outln!("theme set to {} ({})", preset.label(), path.display());
            outln!("running frontends keep their current palette until restarted");
        }
        None => match ovvc_theme::theme_path() {
            Some(path) => {
                outln!("file: {}", path.display());
                match active {
                    Some(preset) => outln!("preset: {} ({})", preset.name(), preset.label()),
                    None if path.exists() => outln!("preset: custom"),
                    None => outln!("preset: phosphor (built in; no file yet)"),
                }
            }
            None => outln!("no config directory; set OVVC_THEME to choose a file"),
        },
    }
    Ok(())
}

/// Which preset the theme file selects, if it matches one exactly.
///
/// A hand-edited file with any changed colour reports no preset, because the
/// list should not claim a palette it is not showing.
fn active_theme_preset() -> Result<Option<Preset>> {
    let Some(path) = ovvc_theme::theme_path() else {
        return Ok(None);
    };
    let Some(theme) = ovvc_theme::load_from(&path)? else {
        return Ok(None);
    };
    Ok(Preset::all()
        .iter()
        .copied()
        .find(|preset| Theme::preset(*preset) == theme))
}

/// Find the attachment a download command names, by full id, id prefix or the
/// file name shown in history.
fn resolve_attachment(
    client: &RemoteClient,
    guild_id: GuildId,
    needle: &str,
    channel: Option<&str>,
) -> Result<Attachment> {
    let needle = needle.trim();
    if needle.is_empty() {
        bail!("no attachment given");
    }
    if let Ok(id) = needle.parse::<AttachmentId>() {
        if let Some(named) = collect_attachments(client, guild_id, channel)?
            .into_iter()
            .find(|attachment| attachment.hash == id)
        {
            return Ok(named);
        }
        return Ok(Attachment {
            hash: id,
            size: 0,
            mime: "application/octet-stream".to_string(),
            name: format!("attachment-{}", id.short()),
        });
    }
    let prefix = needle.to_ascii_lowercase();
    let matches: Vec<Attachment> = collect_attachments(client, guild_id, channel)?
        .into_iter()
        .filter(|attachment| {
            attachment.hash.to_hex().starts_with(&prefix) || attachment.name == needle
        })
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("exactly one match")),
        0 => bail!("no attachment matches {needle}; history shows each file's id"),
        count => bail!("{needle} matches {count} attachments; give more of the id"),
    }
}

/// Every attachment announced in the chosen channel, or in every channel when
/// none is named, newest message first.
fn collect_attachments(
    client: &RemoteClient,
    guild_id: GuildId,
    channel: Option<&str>,
) -> Result<Vec<Attachment>> {
    let channels = match channel {
        Some(name) => vec![client.find_channel(guild_id, name)?],
        None => client.list_channels(guild_id)?,
    };
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    for channel in channels {
        for event in client.history(guild_id, channel.id, 500)? {
            for attachment in event.body.kind.attachments() {
                if seen.insert(attachment.hash) {
                    found.push(attachment.clone());
                }
            }
        }
    }
    Ok(found)
}

/// A file name a download can use without escaping the current directory.
///
/// The announced name comes from a peer, so path separators and leading dots
/// are replaced rather than trusted.
fn safe_download_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .take(80)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | ' ') {
                character
            } else {
                '_'
            }
        })
        .collect();
    while out.starts_with('.') {
        out.remove(0);
    }
    if out.trim().is_empty() {
        out = "attachment".to_string();
    }
    out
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
    outln!("/members           list commune members");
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
                                EventKind::Message { .. }
                                | EventKind::MessageV2 { .. }
                                | EventKind::MessageV3 { .. } => {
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
                    // `ClientEvent` is non-exhaustive, so a variant added by a
                    // newer build is ignored here rather than failing to
                    // compile. Nothing in this loop needs to hear every event.
                    Ok(_) => {}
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
    use clap::Parser;
    use ovvc_core::Identity;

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

    #[test]
    fn commune_alias_and_profile_dm_commands_parse() {
        let guild = Cli::try_parse_from(["ovvc", "commune", "list"]).expect("commune alias");
        assert!(matches!(guild.command, Command::Guild { .. }));

        let profile = Cli::try_parse_from([
            "ovvc",
            "profile",
            "terminal",
            "ada",
            "--about",
            "hello",
            "--pronouns",
            "they/them",
            "--link",
            "https://a.example",
            "--link",
            "https://b.example",
        ])
        .expect("profile flags");
        match profile.command {
            Command::Profile {
                guild,
                name,
                about,
                pronouns,
                link,
            } => {
                assert_eq!(guild, "terminal");
                assert_eq!(name, "ada");
                assert_eq!(about.as_deref(), Some("hello"));
                assert_eq!(pronouns.as_deref(), Some("they/them"));
                assert_eq!(link, ["https://a.example", "https://b.example"]);
            }
            other => panic!("not a profile command: {other:?}"),
        }

        let dm = Cli::try_parse_from(["ovvc", "dm", "terminal", "bob"]).expect("dm");
        assert!(matches!(dm.command, Command::Dm { .. }));
        let dms = Cli::try_parse_from(["ovvc", "dms"]).expect("dms");
        assert!(matches!(dms.command, Command::Dms));
        let member = Cli::try_parse_from(["ovvc", "member", "terminal", "bob"]).expect("member");
        assert!(matches!(member.command, Command::Member { .. }));
    }

    #[test]
    fn profile_validation_matches_the_store_limits() {
        let about = "a".repeat(MAX_PROFILE_ABOUT_BYTES);
        assert!(validate_profile_fields(&about, "", &[]).is_ok());
        let long_about = "a".repeat(MAX_PROFILE_ABOUT_BYTES + 1);
        assert!(validate_profile_fields(&long_about, "", &[]).is_err());

        let pronouns = "p".repeat(MAX_PROFILE_PRONOUNS_BYTES);
        assert!(validate_profile_fields("", &pronouns, &[]).is_ok());
        let long_pronouns = "p".repeat(MAX_PROFILE_PRONOUNS_BYTES + 1);
        assert!(validate_profile_fields("", &long_pronouns, &[]).is_err());

        let five: Vec<String> = (0..MAX_PROFILE_LINKS)
            .map(|index| format!("https://example.com/{index}"))
            .collect();
        assert!(validate_profile_fields("", "", &five).is_ok());
        let mut six = five.clone();
        six.push("https://example.com/5".to_string());
        assert!(validate_profile_fields("", "", &six).is_err());

        let prefix = "https://example.com/";
        let link = format!("{prefix}{}", "a".repeat(MAX_PROFILE_LINK_BYTES - prefix.len()));
        assert_eq!(link.len(), MAX_PROFILE_LINK_BYTES);
        assert!(validate_profile_fields("", "", &[link]).is_ok());
        let long_link = format!("{prefix}{}", "a".repeat(MAX_PROFILE_LINK_BYTES - prefix.len() + 1));
        assert!(validate_profile_fields("", "", &[long_link]).is_err());

        assert!(validate_profile_fields("", "", &["ftp://example.com".to_string()]).is_err());
        assert!(validate_profile_fields("", "", &["https://example.com".to_string()]).is_ok());
    }

    #[test]
    fn profile_lines_show_counts_activity_and_a_self_marker() {
        let me = Identity::from_seed([3u8; 32]).author_id();
        let other = Identity::from_seed([4u8; 32]).author_id();
        let profile = MemberProfile {
            guild_id: GuildId([1; 32]),
            author: me,
            display_name: "Ada".to_string(),
            about: "first\nsecond".to_string(),
            pronouns: "she/her".to_string(),
            links: vec!["https://example.com".to_string()],
            joined_at: 0,
            updated_at: 10,
            message_count: 3,
            last_activity: 0,
        };
        let lines = profile_lines(&profile, me).join("\n");
        assert!(lines.contains("name:       Ada"), "{lines}");
        assert!(lines.contains(&format!("author:     {}", me.short())), "{lines}");
        assert!(lines.contains("joined:     1970-01-01T00:00:00Z"), "{lines}");
        assert!(lines.contains("messages:   3"), "{lines}");
        assert!(lines.contains("you:        yes"), "{lines}");
        assert!(lines.contains("pronouns:   she/her"), "{lines}");
        assert!(lines.contains("  first\n  second"), "{lines}");
        assert!(lines.contains("  https://example.com"), "{lines}");

        let lines = profile_lines(&profile, other).join("\n");
        assert!(lines.contains("you:        no"), "{lines}");

        let empty = MemberProfile {
            about: String::new(),
            pronouns: String::new(),
            links: Vec::new(),
            ..profile
        };
        let lines = profile_lines(&empty, me).join("\n");
        assert!(lines.contains("pronouns:   (none)"), "{lines}");
        assert!(lines.contains("about:\n  (not set)"), "{lines}");
        assert!(lines.contains("links:\n  (none)"), "{lines}");
    }
}
