//! Resolved guild/channel surface and the token file.
//!
//! Resolution happens once at startup: the daemon is asked which guilds the
//! attached author belongs to, which channels are textual, and who the roster
//! members are. Nothing here writes state.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use ovvc_core::{AuthorId, ChannelId, ChannelMeta, ChannelView, GuildId, GuildMeta};
use ovvc_remote::RemoteClient;
use subtle::ConstantTimeEq;

use crate::config::Config;
use crate::rate::{LimitConfig, NickRegistry, TokenRegistry};

/// One guild exposed as an IRC network namespace.
pub struct ExposedGuild {
    pub meta: GuildMeta,
    pub short: String,
}

/// One textual channel exposed as an IRC channel.
pub struct ExposedChannel {
    pub guild_id: GuildId,
    pub meta: ChannelMeta,
    pub view: ChannelView,
    /// The primary IRC name, e.g. `#general`.
    pub name: String,
}

/// The token file, read once. Tokens are compared in constant time.
pub struct TokenStore {
    entries: Vec<TokenEntry>,
}

struct TokenEntry {
    label: String,
    token: String,
}

impl TokenStore {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path else {
            return Ok(Self {
                entries: Vec::new(),
            });
        };
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading IRC token file {}", path.display()))?;
        let mut entries = Vec::new();
        for (index, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (label, token) = match line.split_once(':') {
                Some((label, token)) => (label.trim(), token.trim()),
                None => ("token", line),
            };
            if token.is_empty() {
                bail!(
                    "IRC token file {} line {} has an empty token",
                    path.display(),
                    index + 1
                );
            }
            entries.push(TokenEntry {
                label: label.to_string(),
                token: token.to_string(),
            });
        }
        if entries.is_empty() {
            bail!("IRC token file {} contains no tokens", path.display());
        }
        Ok(Self { entries })
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the matching entry's label, or `None`. Every entry is compared so
    /// the answer does not depend on the token's position in the file.
    pub fn verify(&self, candidate: &str) -> Option<&str> {
        let candidate = candidate.as_bytes();
        let mut matched = None;
        for entry in &self.entries {
            let same: bool = candidate.ct_eq(entry.token.as_bytes()).into();
            if same {
                matched = Some(entry.label.as_str());
            }
        }
        matched
    }
}

/// Everything a connection needs that is not per-session state.
pub struct Gateway {
    pub client: Arc<RemoteClient>,
    pub config: Config,
    pub author: AuthorId,
    pub tokens: TokenStore,
    pub guilds: Vec<ExposedGuild>,
    pub channels: Vec<ExposedChannel>,
    pub channel_index: HashMap<String, usize>,
    pub nicks: HashMap<GuildId, HashMap<AuthorId, String>>,
    pub reverse_nicks: HashMap<GuildId, HashMap<String, AuthorId>>,
    pub token_limits: TokenRegistry,
    pub nick_registry: NickRegistry,
}

impl Gateway {
    pub fn new(client: Arc<RemoteClient>, config: Config) -> Result<Self> {
        let author = client.author_id();
        let tokens = TokenStore::load(config.token_file.as_deref())?;

        let all_guilds = client
            .list_guilds()
            .context("listing guilds for the IRC gateway")?;
        let dm_guilds: Vec<GuildId> = client
            .list_direct_messages()
            .context("listing direct conversations for the IRC gateway")?
            .into_iter()
            .map(|conversation| conversation.guild.id)
            .collect();

        let selected = select_guilds(&config, &all_guilds, &dm_guilds)?;
        if selected.is_empty() {
            bail!("the IRC gateway has no guilds to expose");
        }

        let mut guilds = Vec::new();
        let mut channels = Vec::new();
        let mut nicks = HashMap::new();
        let mut reverse_nicks = HashMap::new();
        let mut used_shorts: HashMap<String, GuildId> = HashMap::new();

        for guild in selected {
            let members = client
                .list_members(guild.id)
                .with_context(|| format!("listing members of guild {}", guild.id))?;
            if !members.iter().any(|member| member.author == author) {
                // The author cannot read a guild it does not belong to, so no
                // listener may reveal it.
                eprintln!(
                    "ovvc-irc: skipping guild {} ({}): author is not a member",
                    guild.name, guild.id
                );
                continue;
            }
            let short = unique_short(&guild, &mut used_shorts);
            let views = client
                .list_channel_views(guild.id)
                .with_context(|| format!("listing channels of guild {}", guild.id))?;
            for view in views {
                if !view.kind.is_textual() {
                    continue;
                }
                let meta = ChannelMeta {
                    id: view.id,
                    guild_id: view.guild_id,
                    name: view.name.clone(),
                    created_by: view.created_by,
                    created_at: view.created_at,
                };
                channels.push(ExposedChannel {
                    guild_id: guild.id,
                    meta,
                    view,
                    name: String::new(),
                });
            }
            let (forward, reverse) = member_nicks(&members);
            nicks.insert(guild.id, forward);
            reverse_nicks.insert(guild.id, reverse);
            guilds.push(ExposedGuild { meta: guild, short });
        }

        if guilds.is_empty() {
            bail!("the IRC gateway has no guilds the author may read");
        }

        assign_channel_names(&guilds, &mut channels);
        let channel_index = build_index(&guilds, &channels);

        Ok(Self {
            client,
            token_limits: TokenRegistry::new(LimitConfig::from_config(&config)),
            config,
            author,
            tokens,
            guilds,
            channels,
            channel_index,
            nicks,
            reverse_nicks,
            nick_registry: NickRegistry::new(),
        })
    }

    pub fn guild(&self, id: GuildId) -> Option<&ExposedGuild> {
        self.guilds.iter().find(|guild| guild.meta.id == id)
    }

    pub fn is_exposed_guild(&self, id: GuildId) -> bool {
        self.guild(id).is_some()
    }

    /// Resolve a JOIN target. Accepts `#channel`, the `#short/channel` alias,
    /// or a bare channel name.
    pub fn channel(&self, target: &str) -> Option<&ExposedChannel> {
        let trimmed = target.trim();
        let with_hash = if trimmed.starts_with('#') {
            trimmed.to_string()
        } else {
            format!("#{}", trimmed.to_ascii_lowercase())
        };
        let key = with_hash.to_ascii_lowercase();
        self.channel_index
            .get(&key)
            .and_then(|index| self.channels.get(*index))
    }

    pub fn channel_by_id(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Option<&ExposedChannel> {
        self.channels
            .iter()
            .find(|channel| channel.guild_id == guild_id && channel.meta.id == channel_id)
    }

    pub fn nick_for(&self, guild_id: GuildId, author: AuthorId) -> String {
        self.nicks
            .get(&guild_id)
            .and_then(|map| map.get(&author))
            .cloned()
            .unwrap_or_else(|| format!("u{}", author.short()))
    }

    pub fn author_for_nick(&self, guild_id: GuildId, nick: &str) -> Option<AuthorId> {
        self.reverse_nicks
            .get(&guild_id)
            .and_then(|map| map.get(&nick.to_ascii_lowercase()))
            .copied()
    }

    pub fn own_nick_hint(&self) -> String {
        self.guilds
            .iter()
            .find_map(|guild| {
                self.nicks
                    .get(&guild.meta.id)
                    .and_then(|map| map.get(&self.author))
                    .cloned()
            })
            .unwrap_or_else(|| format!("u{}", self.author.short()))
    }
}

fn select_guilds(
    config: &Config,
    all: &[GuildMeta],
    dm_guilds: &[GuildId],
) -> Result<Vec<GuildMeta>> {
    if config.allowed_guilds.is_empty() {
        return Ok(all
            .iter()
            .filter(|guild| !dm_guilds.contains(&guild.id))
            .cloned()
            .collect());
    }

    let mut selected: Vec<GuildMeta> = Vec::new();
    for needle in &config.allowed_guilds {
        let needle = needle.trim();
        if needle.is_empty() {
            bail!("allowed_guilds contains an empty entry");
        }
        let lowered = needle.to_ascii_lowercase();
        let matches: Vec<&GuildMeta> = all
            .iter()
            .filter(|guild| {
                guild.id.to_hex() == lowered
                    || guild.id.to_hex().starts_with(&lowered)
                    || guild.name.eq_ignore_ascii_case(needle)
            })
            .collect();
        let guild = match matches.as_slice() {
            [] => bail!("allowed_guilds entry {needle:?} matches no guild"),
            [guild] => (*guild).clone(),
            _ => bail!("allowed_guilds entry {needle:?} matches more than one guild"),
        };
        if !selected.iter().any(|existing| existing.id == guild.id) {
            selected.push(guild);
        }
    }
    Ok(selected)
}

fn unique_short(guild: &GuildMeta, used: &mut HashMap<String, GuildId>) -> String {
    let base = slug(&guild.name);
    let base = if base.is_empty() {
        guild.id.short()
    } else {
        base
    };
    let mut candidate = base.clone();
    if used.contains_key(&candidate) {
        candidate = format!("{base}-{}", &guild.id.short()[..4]);
    }
    let mut counter = 2;
    while used.contains_key(&candidate) {
        candidate = format!("{base}-{}", counter);
        counter += 1;
    }
    used.insert(candidate.clone(), guild.id);
    candidate
}

fn assign_channel_names(guilds: &[ExposedGuild], channels: &mut [ExposedChannel]) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for channel in channels.iter() {
        *counts
            .entry(sanitize_channel_name(&channel.meta.name))
            .or_default() += 1;
    }
    for channel in channels.iter_mut() {
        let base = sanitize_channel_name(&channel.meta.name);
        let shared = counts.get(&base).copied().unwrap_or(0) > 1;
        let guild = guilds
            .iter()
            .find(|guild| guild.meta.id == channel.guild_id);
        let short = guild.map(|guild| guild.short.as_str()).unwrap_or("guild");
        channel.name = if shared {
            format!("#{short}-{}", base.trim_start_matches('#'))
        } else {
            base
        };
    }
}

fn build_index(guilds: &[ExposedGuild], channels: &[ExposedChannel]) -> HashMap<String, usize> {
    let mut index = HashMap::new();
    for (position, channel) in channels.iter().enumerate() {
        index
            .entry(channel.name.to_ascii_lowercase())
            .or_insert(position);
        // An explicit `#guild-short/channel` alias is unambiguous even when
        // two guilds have the same channel name.
        if let Some(guild) = guilds
            .iter()
            .find(|guild| guild.meta.id == channel.guild_id)
        {
            let base = sanitize_channel_name(&channel.meta.name);
            let base = base.trim_start_matches('#');
            index
                .entry(format!("#{}/{base}", guild.short).to_ascii_lowercase())
                .or_insert(position);
        }
    }
    index
}

fn member_nicks(
    members: &[ovvc_core::MemberInfo],
) -> (HashMap<AuthorId, String>, HashMap<String, AuthorId>) {
    let mut sorted: Vec<&ovvc_core::MemberInfo> = members.iter().collect();
    sorted.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
            .then_with(|| a.author.cmp(&b.author))
    });
    let mut forward = HashMap::new();
    let mut reverse = HashMap::new();
    for member in sorted {
        let base = sanitize_nick(&member.display_name);
        let mut nick = base.clone();
        if reverse.contains_key(&nick.to_ascii_lowercase()) {
            nick = format!("{base}-{}", member.author.short());
        }
        let mut counter = 2;
        while reverse.contains_key(&nick.to_ascii_lowercase()) {
            nick = format!("{base}-{}-{counter}", member.author.short());
            counter += 1;
        }
        reverse.insert(nick.to_ascii_lowercase(), member.author);
        forward.insert(member.author, nick);
    }
    (forward, reverse)
}

/// Turn a roster display name into an IRC nickname. Invalid characters become
/// `_`, and a leading digit is prefixed with `u` because it is not a valid
/// nickname start.
pub fn sanitize_nick(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() || ch.is_whitespace() {
            continue;
        }
        let valid = if out.is_empty() {
            ch.is_ascii_alphabetic()
                || matches!(ch, '[' | ']' | '\\' | '`' | '_' | '^' | '{' | '|' | '}')
        } else {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '-' | '[' | ']' | '\\' | '`' | '_' | '^' | '{' | '|' | '}'
                )
        };
        out.push(if valid { ch } else { '_' });
        if out.chars().count() >= 30 {
            break;
        }
    }
    if out.is_empty() {
        out.push('u');
    }
    if out.chars().next().is_some_and(|ch| ch.is_ascii_digit()) {
        out.insert(0, 'u');
    }
    out
}

fn sanitize_channel_name(input: &str) -> String {
    let mut out = String::from("#");
    for ch in input.trim().trim_start_matches('#').chars() {
        if ch.is_control() || matches!(ch, ' ' | ',' | ':' | '\x07') {
            out.push('-');
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    if out.len() == 1 {
        out.push_str("channel");
    }
    out
}

fn slug(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 16 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}
