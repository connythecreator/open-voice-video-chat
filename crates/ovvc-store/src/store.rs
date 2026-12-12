use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rand::RngCore;
use rand::rngs::OsRng;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};

use ovvc_core::attachment::{
    Attachment, AttachmentId, MAX_ATTACHMENT_BYTES, hash_bytes, validate_attachments,
};
use ovvc_core::emoji::{
    CustomEmoji, EMOJI_NAME_TAKEN, EMOJI_NOT_FOUND, EmojiWrite, validate_emoji_name,
};
use ovvc_core::error::{CoreError, Result as CoreResult};
use ovvc_core::identity::Identity;
use ovvc_core::model::{
    AdmissionProof, AdmissionRecord, AuthorId, AuthorState, CategoryMeta, ChannelId, ChannelKind,
    ChannelMeta, ChannelView, EVENT_VERSION, EmojiKind, EventBody, EventId, EventKind, GuildClock,
    GuildId, GuildMeta, MAX_EMOJI_BYTES, MAX_MENTIONS, MAX_PROFILE_ABOUT_BYTES,
    MAX_PROFILE_LINK_BYTES, MAX_PROFILE_LINKS, MAX_PROFILE_PRONOUNS_BYTES, MemberInfo,
    MemberProfile, PrevConflict, ROSTER_ADOPTED_KIND_TAG, RoleId, RosterAdoption, SearchHit,
    SignedEvent, ThreadView, direct_guild_id, now_unix, supported_event_version,
};
use ovvc_core::roles::{
    AuthorizeFacts, BanStatus, DEFAULT_EVERYONE, MAX_OVERRIDES_PER_TARGET, MAX_REASON_BYTES,
    MAX_ROLE_NAME_BYTES, MAX_ROLE_POSITION, MAX_ROLES_PER_GUILD, MAX_TIMEOUT_SECS,
    ModerationAction, ModerationState, ModerationTarget, OWNERSHIP_NOT_IN_RELEASE, Permission,
    Role, RoleOverride, RoleWrite, TimeoutStatus, authorize, effective_permissions,
    everyone_role_id, highest_rank, roles_of,
};
use ovvc_core::timeline::{TimelineEntry, timeline};
use ovvc_core::{
    CreatedGuild, EventPage, IndexedDirectAnnouncement, SearchPage, Storage, SyncCursor,
};

use crate::error::Result;
use crate::fsutil::create_dir_private;
use crate::log::{
    AppendLog, EventLocation, SEGMENT_HEADER_LEN, ScanPosition, read_event, record_exists,
    scan_guild_from, scan_resume_matches,
};
use crate::shard::{
    AUTHOR_ACTIVITY, AUTHOR_CONFLICT, AUTHOR_STATE, BANS, BLOBS, CATEGORIES, CHANNEL_LAYOUT,
    CHANNELS, CUSTOM_EMOJI, DERIVED_INDEX, DM_ANNOUNCEMENTS, EVENTS_BY_CHANNEL, EVENTS_BY_GUILD,
    EVENTS_BY_ID, EventRef, GUILD_CLOCK, GUILDS, MEMBER_HISTORY, MEMBERS, MESSAGE_AUTHOR,
    MESSAGE_DELETED, MESSAGE_EDITS, META_SOURCE, PROFILES, READ_STATE, RECOVERY_STATE, ROLE_ASSIGN,
    ROLE_HISTORY, ROLE_OVERRIDE, ROLES, ROSTER_ADOPTION, ROSTER_MARKER, ShardRouter, THREAD_PARENT,
    TIMEOUTS,
};

const MAX_MESSAGE_BYTES: usize = 16 * 1024;
const MAX_NAME_BYTES: usize = 100;

/// `ROSTER_MARKER` value for a guild a one-time scan found to be legacy.
const ROSTER_MARKER_LEGACY: &[u8] = b"legacy";

/// Stable text for an event refused because its author is not on the roster.
///
/// The wording is a contract: the CLI prints peer errors verbatim, and the
/// membership tests assert on this text, so append detail after a colon rather
/// than rewording it.
pub(crate) const ROSTER_NOT_MEMBER_ERROR: &str = "author not on the roster";
/// Stable text for a legacy `MemberJoined` arriving after a guild adopted a
/// roster: it carries no admission proof, so it cannot create a member.
pub(crate) const ADMISSION_PROOF_REQUIRED_ERROR: &str = "admission proof required";
/// Stable text for a single-use invite redeemed by a second author.
pub(crate) const INVITE_ALREADY_USED_ERROR: &str = "invite already used";
/// Stable text for an admission proof that names a founder other than the
/// guild's.
pub(crate) const ADMISSION_WRONG_FOUNDER_ERROR: &str = "admission proof names another founder";

/// Whether an event kind is a membership event whose own proof admits it.
///
/// These skip the "author was already on the roster" check: a join is exactly
/// the event that puts an author there, and the founder-signed `RosterAdopted`
/// marker is itself the roster. `MemberLeft` and `MemberRenamed` are *not* in
/// this set: they must be authored by an existing member.
fn kind_is_admission_event(kind: &EventKind) -> bool {
    match kind {
        EventKind::MemberJoined { .. } | EventKind::MemberJoinedV2 { .. } => true,
        EventKind::Unknown { tag, .. } => *tag == ROSTER_ADOPTED_KIND_TAG,
        _ => false,
    }
}

/// Say once, per guild, that a legacy log is running without a roster.
///
/// This is deliberately visible on stderr rather than only under
/// `OVVC_NET_TRACE`: a user upgrading an existing commune has to know that
/// imported events are not checked against a roster until the founder adopts
/// one. The name of the command to fix it is part of the message.
fn log_legacy_membership(guild_id: GuildId) {
    use std::sync::{Mutex, OnceLock};
    static LOGGED: OnceLock<Mutex<HashSet<GuildId>>> = OnceLock::new();
    let logged = LOGGED.get_or_init(|| Mutex::new(HashSet::new()));
    let first = match logged.lock() {
        Ok(mut set) => set.insert(guild_id),
        Err(poisoned) => poisoned.into_inner().insert(guild_id),
    };
    if first {
        eprintln!(
            "ovvc-store: commune {guild_id} has no roster marker (no RosterAdopted and no MemberJoinedV2); running legacy membership mode: imported events are not checked against a roster. Run `ovvc guild adopt-roster {guild_id}` as the founder to freeze the current roster and enforce admission."
        );
    }
}

/// Characters that must never reach a terminal or a log line.
///
/// C0/C1 controls and DEL let a peer move the cursor, rewrite the screen, set
/// the window title (OSC 0), write the clipboard (OSC 52), or forge a new log
/// line with an embedded newline. The bidi embedding/override/isolate marks
/// let a display name reorder the text around it (the "Trojan Source" trick).
/// Plain right-to-left text does not need them: the bidi algorithm derives
/// direction from the characters themselves.
fn contains_unsafe_display_chars(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
    })
}

/// The rules a message body or an edit must satisfy, shared by local writes
/// and imports so a peer cannot smuggle in something a local author could not
/// write. Edits are held to exactly the same bar as the messages they replace.
fn validate_message_text(text: &str) -> Result<()> {
    validate_message_text_inner(text, false)
}

/// The same rules, but a message that carries files may have no text at all.
///
/// Sending only an attachment is ordinary chat behaviour, and an empty caption
/// is clearer than making the sender invent one just to satisfy validation.
fn validate_message_text_inner(text: &str, allow_empty: bool) -> Result<()> {
    if text.trim().is_empty() && !allow_empty {
        return Err(CoreError::InvalidInput("message body cannot be empty".to_string()).into());
    }
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "message body exceeds {MAX_MESSAGE_BYTES} bytes"
        ))
        .into());
    }
    if contains_unsafe_display_chars(text) {
        return Err(CoreError::InvalidInput(
            "message body contains control or bidi-format characters".to_string(),
        )
        .into());
    }
    Ok(())
}

/// A reaction emoji is a tiny display string. It is held to the same display
/// safety bar as a message so it cannot move the cursor or rewrite a terminal.
fn validate_emoji(emoji: &str) -> Result<()> {
    if emoji.trim().is_empty() {
        return Err(CoreError::InvalidInput("reaction emoji cannot be empty".to_string()).into());
    }
    if emoji.len() > MAX_EMOJI_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "reaction emoji exceeds {MAX_EMOJI_BYTES} bytes"
        ))
        .into());
    }
    if contains_unsafe_display_chars(emoji) {
        return Err(CoreError::InvalidInput(
            "reaction emoji contains control or bidi-format characters".to_string(),
        )
        .into());
    }
    Ok(())
}

/// The rules a profile event must satisfy, shared by local writes and imports.
///
/// An empty `about` or `pronouns` clears that field, which is how a person
/// removes something they no longer want to show. Links are the opposite: an
/// empty entry is refused rather than silently dropped, so the stored event
/// stays exactly what the author signed.
fn validate_profile(about: &str, pronouns: &str, links: &[String]) -> Result<()> {
    if about.len() > MAX_PROFILE_ABOUT_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "profile about exceeds {MAX_PROFILE_ABOUT_BYTES} bytes"
        ))
        .into());
    }
    if pronouns.len() > MAX_PROFILE_PRONOUNS_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "profile pronouns exceed {MAX_PROFILE_PRONOUNS_BYTES} bytes"
        ))
        .into());
    }
    if contains_unsafe_display_chars(about) || contains_unsafe_display_chars(pronouns) {
        return Err(CoreError::InvalidInput(
            "profile text contains control or bidi-format characters".to_string(),
        )
        .into());
    }
    if links.len() > MAX_PROFILE_LINKS {
        return Err(CoreError::InvalidInput(format!(
            "a profile may carry at most {MAX_PROFILE_LINKS} links"
        ))
        .into());
    }
    for link in links {
        if link.is_empty() {
            return Err(CoreError::InvalidInput("profile link cannot be empty".to_string()).into());
        }
        if link.len() > MAX_PROFILE_LINK_BYTES {
            return Err(CoreError::InvalidInput(format!(
                "profile link exceeds {MAX_PROFILE_LINK_BYTES} bytes"
            ))
            .into());
        }
        if contains_unsafe_display_chars(link) || link.chars().any(char::is_whitespace) {
            return Err(CoreError::InvalidInput(
                "profile link contains whitespace or control characters".to_string(),
            )
            .into());
        }
        if !(link.starts_with("http://") || link.starts_with("https://")) {
            return Err(CoreError::InvalidInput(
                "profile links must use http or https".to_string(),
            )
            .into());
        }
        // A scheme prefix alone is not a link.
        if link.len() <= "https://".len() {
            return Err(CoreError::InvalidInput("profile link has no host".to_string()).into());
        }
    }
    Ok(())
}

/// The channel a message event was written in.
///
/// Every event that names a message target must agree with the target's own
/// channel. Local writes sign their event into that channel and imports are
/// given one in the body, so both paths run this one check rather than each
/// keeping its own copy of the rule.
fn message_target_channel(target: &SignedEvent, action: &str) -> Result<ChannelId> {
    if !target.body.kind.is_message() {
        return Err(CoreError::InvalidInput(format!("{action} target is not a message")).into());
    }
    target
        .body
        .channel_id
        .ok_or_else(|| CoreError::InvalidInput(format!("{action} target has no channel")).into())
}

/// The shared edit/delete rule: the target is a message, a declared channel
/// agrees with it, and only its author may change it.
fn modification_target_channel(
    target: &SignedEvent,
    author: AuthorId,
    declared: Option<ChannelId>,
    action: &str,
) -> Result<ChannelId> {
    let channel_id = message_target_channel(target, action)?;
    if declared.is_some_and(|declared| declared != channel_id) {
        return Err(CoreError::InvalidInput(format!(
            "{action} names a different channel than its target"
        ))
        .into());
    }
    if target.body.author != author {
        return Err(CoreError::InvalidInput(
            "only the author may edit or delete a message".to_string(),
        )
        .into());
    }
    Ok(channel_id)
}

/// The shared reaction rule: any member may react, but the target must be a
/// message in the channel the reaction was written into.
fn reaction_target_channel(
    target: &SignedEvent,
    declared: Option<ChannelId>,
    action: &str,
) -> Result<ChannelId> {
    let channel_id = message_target_channel(target, action)?;
    if declared.is_some_and(|declared| declared != channel_id) {
        return Err(CoreError::InvalidInput(
            "a reaction must target a message in the same channel".to_string(),
        )
        .into());
    }
    Ok(channel_id)
}

/// A read marker may name an event that has not synced yet, but one that is
/// local must belong to the marker's channel.
fn read_marker_target(event: &SignedEvent, channel_id: ChannelId) -> Result<()> {
    if event.body.channel_id != Some(channel_id) {
        return Err(CoreError::InvalidInput(
            "read marker names an event in another channel".to_string(),
        )
        .into());
    }
    Ok(())
}

/// The shared direct-message announcement rule: the peer is somebody else and
/// the DM id is the one that pair derives.
fn direct_message_target(author: AuthorId, peer: AuthorId, dm: GuildId) -> Result<()> {
    if peer == author {
        return Err(CoreError::InvalidInput(
            "a direct-message announcement names its own author as the peer".to_string(),
        )
        .into());
    }
    if dm != direct_guild_id(&author, &peer) {
        return Err(CoreError::InvalidInput(
            "direct-message commune id does not match the two authors".to_string(),
        )
        .into());
    }
    Ok(())
}

/// How far ahead of the local guild clock an imported event may be. A peer
/// that has a longer history than us syncs that history first, so a genuine
/// event is never far ahead; an absurd value would poison our own clock (every
/// local event would then be stamped near `u64::MAX`).
const MAX_LAMPORT_JUMP: u64 = 1_000_000;

/// Events may not claim to be from more than a day in the future. Clocks
/// disagree between machines; a day is well beyond any plausible skew.
const MAX_FUTURE_SKEW_SECS: u64 = 86_400;

/// How many events one author may add to one commune's log.
///
/// Every event is replicated to every member, so an author who can append
/// without bound is a permanent log-growth attack. The cap is per author and
/// per guild, generous for a person (200,000 events) and finite for a peer.
/// It is checked on import only, so a locally active author is never locked
/// out mid-session, and it does not depend on the roster: membership is the
/// membership-auth lane's decision.
const MAX_EVENTS_PER_AUTHOR: u64 = 200_000;

/// Stable prefix of the error used when an author has used up their budget.
/// Callers and telemetry match on this string, so the wording is frozen.
const AUTHOR_BUDGET_ERROR: &str = "author log budget exhausted";

/// How many events recovery indexes in one guild transaction pair.
///
/// The commit is fsynced, so one commit per event makes a large upgrade look
/// hung. Batching keeps memory bounded and still lets a validation rule see
/// everything the previous batch committed.
const RECOVERY_BATCH_EVENTS: usize = 5_000;

/// How many imported events one page batch may hold before it commits.
///
/// The sync protocol sends at most `SYNC_BATCH` (500) events per page, so a
/// page of content events normally flushes exactly once. A smaller chunk than
/// `RECOVERY_BATCH_EVENTS` keeps a single fsync burst short (well under the
/// segment size) and bounds how long a batch can sit between two commits.
const IMPORT_BATCH_EVENTS: usize = 500;

/// Byte ceiling for one import batch, independent of the event count.
///
/// Records may be up to `MAX_RECORD_BYTES` (1 MiB), so an event-count-only cap
/// could hold half a gigabyte. 4 MiB is a handful of maximum-size events or
/// thousands of ordinary ones, and keeps the log write burst one fsync.
const IMPORT_BATCH_BYTES: usize = 4 * 1024 * 1024;

/// How many event rows one search scan may inspect before it stops.
///
/// Search runs under the caller's store mutex, so an unbounded walk of a huge
/// guild would block every other operation for its whole duration. The bound
/// is generous for ordinary guilds (the newest 20,000 events) and finite for a
/// pathological one; when it is hit, `SearchPage::more` is true so the caller
/// knows the answer is partial instead of silently wrong. A query with no
/// matches cannot run longer than this.
const SEARCH_SCAN_EVENTS: usize = 20_000;

/// The latest edit of one message by one author, as the derived index stores
/// it. Search reads this row instead of collecting edit events during a walk.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct EditRecord {
    lamport: u64,
    event_id: EventId,
    body: String,
}

/// The latest profile event for one author, as the derived index stores it.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ProfileRecord {
    lamport: u64,
    event_id: EventId,
    about: String,
    pronouns: String,
    links: Vec<String>,
    avatar: Option<AttachmentId>,
    updated_at: u64,
}

/// One live custom emoji or sticker, as the guild shard stores it.
///
/// `lamport`/`event_id` repeat the winning source from `META_SOURCE` so a list
/// can report the `(lamport, event_id)` position without a second lookup. The
/// row exists only while the name is live; a delete removes it and leaves a
/// tombstone in `META_SOURCE`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct EmojiRow {
    image: AttachmentId,
    animated: bool,
    kind: EmojiKind,
    lamport: u64,
    event_id: EventId,
}

impl EmojiRow {
    fn into_public(self, guild_id: GuildId, name: String) -> CustomEmoji {
        CustomEmoji {
            guild_id,
            name,
            image: self.image,
            animated: self.animated,
            kind: self.kind,
            lamport: self.lamport,
            event_id: self.event_id,
        }
    }
}

/// Derived per-author activity: the fold `member_profile` used to compute by
/// walking the whole guild.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct AuthorActivity {
    last_activity: u64,
    message_count: u64,
}

/// One `DirectMessageOpened` row in a guild's derived announcement index.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DmAnnouncement {
    dm: GuildId,
    author: AuthorId,
    peer: AuthorId,
    timestamp: u64,
}

/// One page of imported events waiting for its single log sync and commit pair.
///
/// Only events that change no index row `validate_import` reasons about are
/// queued here: messages, reactions, read markers, profile updates and DM
/// announcements. A channel, member, roster, role or guild event flushes the
/// batch and is committed alone, so the next event in the page still sees the
/// row it wrote. Everything below is the small amount of state a content event
/// *does* change, projected forward so the next validation sees its own page.
struct PendingImport {
    guild_id: GuildId,
    bytes: usize,
    last_lamport: u64,
    events: Vec<(EventLocation, SignedEvent)>,
    /// Event id -> index into `events`, so a duplicate or a reply target from
    /// earlier in the same page resolves without touching the log.
    by_id: HashMap<EventId, usize>,
    /// Committed author head advanced by every event in the batch.
    authors: HashMap<AuthorId, AuthorState>,
}

impl PendingImport {
    fn new(guild_id: GuildId) -> Self {
        Self {
            guild_id,
            bytes: 0,
            last_lamport: 0,
            events: Vec::new(),
            by_id: HashMap::new(),
            authors: HashMap::new(),
        }
    }

    fn is_full(&self) -> bool {
        self.events.len() >= IMPORT_BATCH_EVENTS || self.bytes >= IMPORT_BATCH_BYTES
    }
}

/// Whether an event can wait for the end of the page to be indexed.
///
/// A batch holds only events that write no metadata row another validation
/// reads: no channel, category, member, roster, role, guild or moderation row.
/// The conservative default is "commit alone", so a new kind never slips into
/// a batch before somebody has checked what it writes.
fn import_can_batch(kind: &EventKind) -> bool {
    match kind {
        EventKind::Message { .. }
        | EventKind::MessageV2 { .. }
        | EventKind::MessageV3 { .. }
        | EventKind::MessageEdited { .. }
        | EventKind::MessageDeleted { .. }
        | EventKind::MessagePurged { .. }
        | EventKind::ReactionAdded { .. }
        | EventKind::ReactionRemoved { .. }
        | EventKind::ReadUpTo { .. }
        | EventKind::MemberProfileUpdated { .. }
        | EventKind::MemberProfileUpdatedV2 { .. }
        | EventKind::DirectMessageOpened { .. } => true,
        // Unknown kinds write nothing except the generic event rows, apart
        // from the adopted-roster marker, which is guild policy.
        EventKind::Unknown { tag, .. } => *tag != ROSTER_ADOPTED_KIND_TAG,
        _ => false,
    }
}

/// One channel's sidebar placement.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct ChannelLayout {
    kind: ChannelKind,
    parent: Option<ChannelId>,
}

impl Default for ChannelLayout {
    fn default() -> Self {
        Self {
            kind: ChannelKind::Text,
            parent: None,
        }
    }
}

/// Where a role question is answered (§5.1).
///
/// The import gate evaluates rights at the event's position; the local write
/// gate evaluates them at the head, because the event it is about to sign has
/// no position yet.
#[derive(Clone, Copy)]
enum RoleLookup {
    Head,
    At(SyncCursor),
}

pub struct Store {
    shards: ShardRouter,
    root: PathBuf,
    /// Open append logs, one per guild. Behind a `RefCell` so the read path can
    /// settle a pending import batch (which needs `&mut AppendLog`) without
    /// making every read take `&mut self`.
    logs: RefCell<HashMap<GuildId, AppendLog>>,
    /// The import page currently waiting for its one sync and commit pair.
    pending_import: RefCell<Option<PendingImport>>,
    /// A test-only fault injector for the index commit. It lets the durability
    /// tests leave the payload durable but the index behind, which is the state
    /// a real failed commit produces.
    #[cfg(test)]
    fail_index_commit: AtomicBool,
    /// A test-only switch that abandons the batch exactly where a crash between
    /// the log fsync and the index commit would: the payload is durable, the
    /// index transaction never runs, and no in-process recovery follows.
    #[cfg(test)]
    crash_before_index_commit: AtomicBool,
    /// How many times recovery has run. Only the durability tests read it.
    #[cfg(test)]
    recoveries: AtomicUsize,
    /// Index transaction pairs committed by the import path. Only the batching
    /// tests read it.
    #[cfg(test)]
    import_commits: AtomicUsize,
    /// Whole-log derived-index backfills. Only the store tests read it; a
    /// healthy open after creation/import reports zero.
    #[cfg(test)]
    derived_backfills: AtomicUsize,
    /// Log fsyncs issued by the import path. Only the batching tests read it.
    #[cfg(test)]
    syncs: AtomicUsize,
    /// Records recovery indexed in one pass. Only the crash test reads it.
    #[cfg(test)]
    recovery_indexed: AtomicUsize,
}

impl Store {
    /// Open (or create) the store rooted at `root`.
    pub fn open(root: &Path) -> CoreResult<Self> {
        Self::open_inner(root).map_err(Into::into)
    }

    fn open_inner(root: &Path) -> Result<Self> {
        create_dir_private(root)?;
        let shards = ShardRouter::open(root)?;

        let mut store = Self {
            shards,
            root: root.to_path_buf(),
            logs: RefCell::new(HashMap::new()),
            pending_import: RefCell::new(None),
            #[cfg(test)]
            fail_index_commit: AtomicBool::new(false),
            #[cfg(test)]
            crash_before_index_commit: AtomicBool::new(false),
            #[cfg(test)]
            recoveries: AtomicUsize::new(0),
            #[cfg(test)]
            import_commits: AtomicUsize::new(0),
            #[cfg(test)]
            derived_backfills: AtomicUsize::new(0),
            #[cfg(test)]
            syncs: AtomicUsize::new(0),
            #[cfg(test)]
            recovery_indexed: AtomicUsize::new(0),
        };
        store.recover()?;
        Ok(store)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The index shard for `guild_id`, opened on first use.
    fn guild_db(&self, guild_id: GuildId) -> Result<Arc<Database>> {
        self.shards.guild_db(guild_id)
    }
}

impl Store {
    fn create_guild_inner(&mut self, name: &str, identity: &Identity) -> Result<CreatedGuild> {
        let name = validate_name(name, "commune name")?;
        let guild_id = random_guild_id();
        // The founder joins through the same `MemberJoined` event as every
        // other member. Posting a message is not what puts somebody on the
        // roster, so the creation path has to say so explicitly.
        let display_name = identity.author_id().short();
        self.create_guild_with_id_inner(guild_id, name, &display_name, identity)
    }

    /// Create a guild under an id chosen by the caller.
    ///
    /// The DM path needs this because both people derive the same id from
    /// their keys. The founder is recorded through `MemberJoined`, which is
    /// the same roster event every other join uses.
    fn create_guild_with_id_inner(
        &mut self,
        guild_id: GuildId,
        name: &str,
        display_name: &str,
        identity: &Identity,
    ) -> Result<CreatedGuild> {
        let name = validate_name(name, "commune name")?;
        let display_name = validate_name(display_name, "display name")?;
        // The guild row is the authority, not the shard file: reads create the
        // shard on demand, so an empty shard says nothing about whether the
        // commune exists. Recovery rebuilds the row from the log, so a guild
        // with history always has one.
        if self.get_guild_inner(guild_id)?.is_some() {
            return Err(
                CoreError::InvalidInput(format!("commune {guild_id} already exists")).into(),
            );
        }
        let channel_id = random_channel_id();

        let guild_event = self.append_new_event(
            guild_id,
            None,
            EventKind::GuildCreated {
                name: name.to_string(),
            },
            identity,
        )?;
        let channel_event = self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ChannelCreated {
                name: "general".to_string(),
            },
            identity,
        )?;
        self.append_new_event(
            guild_id,
            None,
            EventKind::MemberJoined {
                display_name: display_name.to_string(),
            },
            identity,
        )?;

        let guild = self
            .get_guild_inner(guild_id)?
            .ok_or_else(|| CoreError::NotFound(format!("commune {guild_id}")))?;
        let general = self
            .get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;

        // The derived rows for these events were written as they were
        // appended, so this guild never needs the one-time backfill scan.
        write_derived_marker(self.guild_db(guild_id)?.as_ref(), guild_id)?;

        debug_assert_eq!(guild.created_at, guild_event.body.timestamp);
        debug_assert_eq!(general.created_at, channel_event.body.timestamp);
        Ok(CreatedGuild { guild, general })
    }

    fn append_member_joined_inner(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let display_name = validate_name(display_name, "display name")?.to_string();
        if self
            .get_member_inner(guild_id, identity.author_id())?
            .is_some()
        {
            return Ok(None);
        }
        let event = self.append_new_event(
            guild_id,
            None,
            EventKind::MemberJoined { display_name },
            identity,
        )?;
        Ok(Some(event))
    }

    /// Append this identity's proof-backed join, if it is not on the roster.
    ///
    /// The proof is checked against the guild and the local author before
    /// signing, so a local write cannot carry a code minted for a different
    /// guild or (when it names one) a different invitee. It is a signed event
    /// like any other, so peers that import it re-check the same proof.
    fn append_member_joined_v2_inner(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        admission: AdmissionProof,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        admission.verify_for(guild_id, identity.author_id(), now_unix())?;
        let display_name = validate_name(display_name, "display name")?.to_string();
        if self
            .get_member_inner(guild_id, identity.author_id())?
            .is_some()
        {
            return Ok(None);
        }
        let event = self.append_new_event(
            guild_id,
            None,
            EventKind::MemberJoinedV2 {
                display_name,
                admission,
            },
            identity,
        )?;
        Ok(Some(event))
    }

    fn create_channel_inner(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> Result<(ChannelMeta, SignedEvent)> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let name = validate_name(name, "channel name")?;
        let channel_id = random_channel_id();
        let event = self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ChannelCreated {
                name: name.to_string(),
            },
            identity,
        )?;
        let channel = self
            .get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;
        Ok((channel, event))
    }

    fn create_channel_in_inner(
        &mut self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
        identity: &Identity,
    ) -> Result<(ChannelMeta, SignedEvent)> {
        if kind == ChannelKind::Text && parent.is_none() {
            return self.create_channel_inner(guild_id, name, identity);
        }
        if kind == ChannelKind::Thread {
            return Err(CoreError::InvalidInput(
                "a thread must name its parent message; use create_thread".to_string(),
            )
            .into());
        }
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let name = validate_name(name, "channel name")?;
        if let Some(parent) = parent
            && self.get_category_inner(guild_id, parent)?.is_none()
        {
            return Err(CoreError::NotFound(format!("category {parent}")).into());
        }
        let channel_id = random_channel_id();
        let event = self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ChannelCreatedV2 {
                name: name.to_string(),
                kind,
                parent,
            },
            identity,
        )?;
        let channel = self
            .get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;
        Ok((channel, event))
    }

    fn create_thread_inner(
        &mut self,
        guild_id: GuildId,
        name: &str,
        parent_message: EventId,
        identity: &Identity,
    ) -> Result<(ChannelMeta, SignedEvent)> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let name = validate_name(name, "thread name")?;
        // Resolving the parent first gives the caller one stable error for a
        // missing message, a reply to a non-message, a nested thread or a
        // voice/forum parent; the write gate then applies `CREATE_THREADS`.
        self.validate_thread_parent_inner(guild_id, parent_message)?;
        let channel_id = random_channel_id();
        let event = self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ChannelCreatedV3 {
                name: name.to_string(),
                kind: ChannelKind::Thread,
                // A thread is placed by its parent message, not by a sidebar
                // category; leaving this `None` keeps `ChannelView::parent`
                // meaning exactly what it did before threads existed.
                parent: None,
                parent_message: Some(parent_message),
            },
            identity,
        )?;
        let channel = self
            .get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;
        Ok((channel, event))
    }

    /// Resolve a thread's parent message to the text channel it belongs to.
    fn validate_thread_parent_inner(
        &self,
        guild_id: GuildId,
        parent_message: EventId,
    ) -> Result<ChannelId> {
        let event = self
            .get_event_inner(guild_id, parent_message)?
            .ok_or_else(|| CoreError::NotFound(format!("parent message {parent_message}")))?;
        if !event.body.kind.is_message() {
            return Err(CoreError::InvalidInput(format!(
                "parent message {parent_message} is not a message"
            ))
            .into());
        }
        let parent_channel = event.body.channel_id.ok_or_else(|| {
            CoreError::InvalidInput(format!("parent message {parent_message} has no channel"))
        })?;
        let Some(layout) = self.channel_layout_inner(guild_id, parent_channel)? else {
            return Err(CoreError::NotFound(format!("channel {parent_channel}")).into());
        };
        let kind = layout.kind;
        if kind == ChannelKind::Thread {
            return Err(CoreError::InvalidInput(
                "nested threads are not allowed: the parent message is already in a thread"
                    .to_string(),
            )
            .into());
        }
        if !kind.is_textual() {
            return Err(CoreError::InvalidInput(format!(
                "threads can only be opened on a text channel, not a {} channel",
                kind.label()
            ))
            .into());
        }
        Ok(parent_channel)
    }

    fn channel_layout_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<ChannelLayout>> {
        if self.get_channel_inner(guild_id, channel_id)?.is_none() {
            return Ok(None);
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CHANNEL_LAYOUT)?;
        let Some(value) = table.get(channel_key(guild_id, channel_id).as_slice())? else {
            // A channel created before `ChannelCreatedV2` has no layout row;
            // it is a plain text channel.
            return Ok(Some(ChannelLayout::default()));
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    fn thread_parent_message_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<EventId>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(THREAD_PARENT)?;
        let Some(value) = table.get(channel_key(guild_id, channel_id).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(EventId::from_slice(value.value())?))
    }

    fn create_category_inner(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> Result<(CategoryMeta, SignedEvent)> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let name = validate_name(name, "category name")?;
        let category_id = random_channel_id();
        let event = self.append_new_event(
            guild_id,
            Some(category_id),
            EventKind::CategoryCreated {
                name: name.to_string(),
            },
            identity,
        )?;
        let category = self
            .get_category_inner(guild_id, category_id)?
            .ok_or_else(|| CoreError::NotFound(format!("category {category_id}")))?;
        Ok((category, event))
    }

    fn rename_channel_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        self.get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;
        let name = validate_name(name, "channel name")?;
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ChannelRenamed {
                target: channel_id,
                name: name.to_string(),
            },
            identity,
        )
    }

    fn move_channel_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        self.get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;
        if let Some(parent) = parent
            && self.get_category_inner(guild_id, parent)?.is_none()
        {
            return Err(CoreError::NotFound(format!("category {parent}")).into());
        }
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ChannelMoved {
                target: channel_id,
                parent,
            },
            identity,
        )
    }

    fn post_message_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        self.post_message_rich_inner(guild_id, channel_id, body, None, &[], &[], identity)
    }

    // Mirrors `Storage::post_message_rich`, so the long argument list is the
    // shape of the event rather than an accident; see that method's note.
    #[allow(clippy::too_many_arguments)]
    fn post_message_rich_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let channel = self
            .get_channel_inner(guild_id, channel_id)?
            .ok_or_else(|| CoreError::NotFound(format!("channel {channel_id}")))?;
        if channel.guild_id != guild_id {
            return Err(
                CoreError::InvalidInput("channel does not belong to commune".to_string()).into(),
            );
        }
        validate_message_text_inner(body, !attachments.is_empty())?;

        if let Some(target) = reply_to {
            let target_event = self
                .get_event_inner(guild_id, target)?
                .ok_or_else(|| CoreError::NotFound(format!("message {target}")))?;
            if !target_event.body.kind.is_message() {
                return Err(CoreError::InvalidInput(format!(
                    "reply target {target} is not a message"
                ))
                .into());
            }
            if target_event.body.channel_id != Some(channel_id) {
                return Err(CoreError::InvalidInput(
                    "a reply must target a message in the same channel".to_string(),
                )
                .into());
            }
        }

        // De-duplicate while preserving the order the sender wrote them in, so
        // the stored event is deterministic for a given input text.
        let mut unique: Vec<AuthorId> = Vec::with_capacity(mentions.len());
        for mention in mentions {
            if !unique.contains(mention) {
                unique.push(*mention);
            }
        }
        if unique.len() > MAX_MENTIONS {
            return Err(CoreError::InvalidInput(format!(
                "a message may mention at most {MAX_MENTIONS} members"
            ))
            .into());
        }

        if !attachments.is_empty() {
            validate_attachments(attachments)?;
        }

        let kind = if !attachments.is_empty() {
            EventKind::MessageV3 {
                body: body.to_string(),
                reply_to,
                mentions: unique,
                attachments: attachments.to_vec(),
            }
        } else if reply_to.is_none() && unique.is_empty() {
            EventKind::Message {
                body: body.to_string(),
            }
        } else {
            EventKind::MessageV2 {
                body: body.to_string(),
                reply_to,
                mentions: unique,
            }
        };
        self.append_new_event(guild_id, Some(channel_id), kind, identity)
    }

    /// The channel of a message that `author` is allowed to modify.
    ///
    /// Local writes check this before appending so a frontend gets a useful
    /// error; peers enforce the same rule again when folding the timeline, so a
    /// forged edit that skips this check never reaches a rendered message.
    fn message_channel_for_author(
        &self,
        guild_id: GuildId,
        target: EventId,
        author: AuthorId,
        action: &str,
    ) -> Result<ChannelId> {
        let event = self
            .get_event_inner(guild_id, target)?
            .ok_or_else(|| CoreError::NotFound(format!("message {target}")))?;
        modification_target_channel(&event, author, None, action)
    }

    fn edit_message_inner(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        validate_message_text(body)?;
        let channel_id =
            self.message_channel_for_author(guild_id, target, identity.author_id(), "edit")?;
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::MessageEdited {
                target,
                body: body.to_string(),
            },
            identity,
        )
    }

    fn delete_message_inner(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let channel_id =
            self.message_channel_for_author(guild_id, target, identity.author_id(), "delete")?;
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::MessageDeleted { target },
            identity,
        )
    }

    /// The channel of a message any member is allowed to react to.
    fn message_channel_for_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        action: &str,
    ) -> Result<ChannelId> {
        let event = self
            .get_event_inner(guild_id, target)?
            .ok_or_else(|| CoreError::NotFound(format!("message {target}")))?;
        reaction_target_channel(&event, None, action)
    }

    fn add_reaction_inner(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        validate_emoji(emoji)?;
        let channel_id = self.message_channel_for_reaction(guild_id, target, "reaction")?;
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ReactionAdded {
                target,
                emoji: emoji.to_string(),
            },
            identity,
        )
    }

    fn remove_reaction_inner(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        validate_emoji(emoji)?;
        let channel_id = self.message_channel_for_reaction(guild_id, target, "reaction")?;
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ReactionRemoved {
                target,
                emoji: emoji.to_string(),
            },
            identity,
        )
    }

    fn mark_read_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        self.validate_channel(guild_id, channel_id)?;
        // A marker for an event that has not synced yet is still valid: the
        // identity may have read it on another device. When it is local it
        // must belong to the same channel, otherwise the count would skip
        // unrelated history.
        if let Some(event) = self.get_event_inner(guild_id, event_id)? {
            read_marker_target(&event, channel_id)?;
        }
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::ReadUpTo { event_id },
            identity,
        )
    }

    fn read_cursor_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
    ) -> Result<SyncCursor> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(READ_STATE)?;
        let key = read_key(guild_id, channel_id, author);
        match table.get(key.as_slice())? {
            Some(value) => Ok(postcard::from_bytes(value.value())?),
            None => Ok(SyncCursor::start()),
        }
    }

    /// Every event in a channel strictly after `cursor`, in log order.
    ///
    /// The scan is bounded by both `limit` and `max_bytes`, exactly like
    /// [`Self::events_after_inner`]. A single event over the byte budget is
    /// still returned alone so a page always makes progress.
    fn channel_events_after_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: SyncCursor,
        limit: usize,
        max_bytes: usize,
    ) -> Result<EventPage> {
        if limit == 0 {
            return Ok(EventPage {
                events: Vec::new(),
                more: true,
            });
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_CHANNEL)?;
        let prefix = channel_prefix(guild_id, channel_id);
        // The cursor is inside this channel's key space, so a cursor from
        // another channel cannot name a key here. That is the second half of
        // the per-channel cursor rule: the caller also validates the event id
        // before asking, but a wrong id must never silently mean "start over".
        let start = channel_event_key(
            guild_id,
            channel_id,
            cursor.lamport,
            cursor.event_id.unwrap_or(EventId([0u8; 32])),
        );
        let mut locations = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;
        for item in table.range::<&[u8]>(start.as_slice()..)? {
            let (key, value) = item?;
            let key = key.value();
            if !key.starts_with(&prefix) || key.len() != prefix.len() + 8 + 32 {
                if !key.starts_with(&prefix) {
                    break;
                }
                continue;
            }
            let mut lamport_bytes = [0u8; 8];
            lamport_bytes.copy_from_slice(&key[prefix.len()..prefix.len() + 8]);
            let lamport = u64::from_be_bytes(lamport_bytes);
            let event_id = EventId::from_slice(&key[prefix.len() + 8..])?;
            if !cursor.is_before(lamport, event_id) {
                continue;
            }
            let location = EventLocation::from_bytes(value.value())?;
            if locations.len() >= limit
                || (!locations.is_empty() && bytes + location.len as usize > max_bytes)
            {
                more = true;
                break;
            }
            bytes += location.len as usize;
            locations.push(location);
        }
        drop(table);
        drop(txn);

        let mut events = Vec::with_capacity(locations.len());
        for location in locations {
            let event = read_event(&self.guild_dir(guild_id), location)?;
            event.verify()?;
            events.push(event);
        }
        Ok(EventPage { events, more })
    }

    fn unread_counts_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> Result<HashMap<ChannelId, usize>> {
        let mut counts = HashMap::new();
        for channel in self.list_channels_inner(guild_id)? {
            let cursor = self.read_cursor_inner(guild_id, channel.id, author)?;
            let events = self
                .channel_events_after_inner(guild_id, channel.id, cursor, usize::MAX, usize::MAX)?
                .events;
            if events.is_empty() {
                continue;
            }
            let unread = timeline(&events)?
                .into_iter()
                .filter(|entry| match entry {
                    TimelineEntry::Message { event, .. } => event.body.author != author,
                    _ => false,
                })
                .count();
            if unread > 0 {
                counts.insert(channel.id, unread);
            }
        }
        Ok(counts)
    }

    /// Import a signed event received from a peer.
    ///
    /// Returns `true` when the event was new and appended, `false` when it was
    /// already present.
    ///
    /// Every event is validated and signature-checked one at a time, exactly as
    /// before. The I/O is what changes: content events wait in a bounded page
    /// batch, and the batch is made durable with one log fsync followed by one
    /// guild-shard transaction and one meta transaction (see
    /// [`Store::flush_import_batch`]). An event that writes a row another
    /// validation reads flushes the batch and is committed on its own.
    fn import_event_inner(&mut self, event: SignedEvent) -> Result<bool> {
        // Validate cheap, purely structural fields before paying for an
        // Ed25519 verification. An oversized body must be rejected without
        // first hashing and verifying it.
        self.validate_import(&event)?;
        let event_id = event.verify()?;
        // A retried or replayed event is already stored; it must be reported
        // as a duplicate rather than judged against the author's chain, which
        // has moved on since it was written.
        if self.has_event_inner(event_id)? {
            return Ok(false);
        }
        // Only events that are new *and* authentic are judged for equivocation
        // and budget, so an unsigned stranger cannot grow either record.
        self.link_author_history(&event)?;
        self.check_author_budget(&event)?;
        if import_can_batch(&event.body.kind) {
            self.queue_import(event_id, event)
        } else {
            // A structural event writes a row the next validation reads. Make
            // the content page durable first, then commit this event alone, so
            // the next event in the page still sees the row it wrote.
            self.flush_import_batch()?;
            let imported = self.append_signed_event(event)?;
            Ok(imported)
        }
    }

    /// Append one validated content event to the open page batch.
    ///
    /// The record is written but not fsynced and not indexed yet. The batch is
    /// bounded by both event count and bytes so a page cannot hold the store
    /// allocation or a single fsync burst open without limit.
    fn queue_import(&mut self, event_id: EventId, event: SignedEvent) -> Result<bool> {
        let guild_id = event.body.guild_id;
        // A store serves several guilds but a batch belongs to one log. A
        // page from another guild starts a new batch.
        if self
            .pending_import
            .borrow()
            .as_ref()
            .is_some_and(|batch| batch.guild_id != guild_id)
        {
            self.flush_import_batch()?;
        }

        let payload = event.to_bytes()?;
        let location = match self.with_log(guild_id, |log| log.append_unsynced(&payload)) {
            Ok(location) => location,
            Err(error) => {
                // Records before the failed one are written. Make them durable
                // and indexed before reporting the failure, so the caller's
                // view of what landed stays true.
                self.flush_import_batch()?;
                return Err(error);
            }
        };

        let author = event.body.author;
        let old_state = self.read_author_state(guild_id, author)?;
        let new_state = advance_author_state(old_state, &event.body, event_id);
        {
            let mut pending = self.pending_import.borrow_mut();
            let batch = pending.get_or_insert_with(|| PendingImport::new(guild_id));
            let index = batch.events.len();
            batch.bytes += payload.len();
            batch.last_lamport = batch.last_lamport.max(event.body.lamport);
            batch.by_id.insert(event_id, index);
            batch.authors.insert(author, new_state);
            batch.events.push((location, event));
        }

        if self
            .pending_import
            .borrow()
            .as_ref()
            .is_some_and(PendingImport::is_full)
        {
            self.flush_import_batch()?;
        }
        Ok(true)
    }

    /// Commit the open import batch: one log fsync, one guild transaction, one
    /// meta transaction.
    ///
    /// Crash boundary: the payloads are made durable by the fsync first, then
    /// the guild shard commits, then the meta shard commits the event
    /// directory and the advance of the durable recovery cursor. A crash
    /// between the fsync and the guild commit leaves complete records in the
    /// log but no index row; the cursor still stops inside the previous batch,
    /// so the next open replays this page (plus at most that one re-read
    /// record). A crash between the two commits leaves guild rows but no meta
    /// row; the same replay rewrites both idempotently. Nothing here claims
    /// per-event atomicity: an event is durable at the batch boundary, not when
    /// `import_event` returns.
    ///
    /// A failed commit runs the same recovery as the single-event path: reopen
    /// and repair the guild log, then re-index from the durable cursor, and
    /// report the original error only if a payload still has no row.
    fn flush_import_batch(&self) -> Result<()> {
        let Some(batch) = self.pending_import.borrow_mut().take() else {
            return Ok(());
        };
        if batch.events.is_empty() {
            return Ok(());
        }

        #[cfg(test)]
        if self.crash_before_index_commit.load(Ordering::SeqCst) {
            // The log is durable and the batch is dropped without an index
            // commit, exactly the window a SIGKILL there leaves behind.
            self.crash_before_index_commit
                .store(false, Ordering::SeqCst);
            self.with_log(batch.guild_id, |log| log.sync_data())?;
            #[cfg(test)]
            self.syncs.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }

        let guild_id = batch.guild_id;
        match self.try_flush_import_batch(&batch) {
            Ok(()) => Ok(()),
            Err(error) => {
                let path = self.guild_dir(guild_id);
                self.recover_guild(guild_id, &path, false)?;
                for (_, event) in &batch.events {
                    if !self.has_event_inner(event.id()?)? {
                        return Err(error);
                    }
                }
                Ok(())
            }
        }
    }

    fn try_flush_import_batch(&self, batch: &PendingImport) -> Result<()> {
        let guild_id = batch.guild_id;
        // One fsync for the whole burst. A reader may already see the bytes,
        // but they are only promised durable after this returns.
        let position = self.with_log(guild_id, |log| {
            log.sync_data()?;
            Ok(log.position())
        })?;
        #[cfg(test)]
        self.syncs.fetch_add(1, Ordering::SeqCst);

        // The guild shard commits first: the payloads are durable in that
        // guild's log, so recovery can rebuild the meta directory from it.
        let guild_db = self.guild_db(guild_id)?;
        let guild_txn = guild_db.begin_write()?;
        for (location, event) in &batch.events {
            insert_guild_event_indexes(&guild_txn, event.id()?, *location, event, true)?;
        }
        // The batch wrote every derived row it needed, so a later open must not
        // rescan the whole log to rebuild them.
        {
            let mut marker = guild_txn.open_table(DERIVED_INDEX)?;
            marker.insert(guild_id.as_bytes().as_slice(), DERIVED_INDEX_VERSION)?;
        }

        #[cfg(test)]
        if self.fail_index_commit.swap(false, Ordering::SeqCst) {
            // Leave both transactions uncommitted, exactly as a failed commit
            // does, then report the failure.
            return Err(CoreError::Backend("injected index commit failure".to_string()).into());
        }

        guild_txn.commit()?;

        // The meta transaction carries the event directory *and* the durable
        // cursor, so a committed batch can never be followed by a cursor that
        // still points before it, and a failed one never advances the cursor.
        let meta_txn = self.shards.meta().begin_write()?;
        for (location, event) in &batch.events {
            insert_meta_event_indexes(&meta_txn, event.id()?, guild_id, *location, event)?;
        }
        write_recovery_cursor_in(&meta_txn, guild_id, &position)?;
        meta_txn.commit()?;

        #[cfg(test)]
        self.import_commits.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Refuse an import once its author has used up the commune's log budget.
    ///
    /// `AUTHOR_STATE.next_seq` is the number of events the author has in this
    /// guild (the chain is linked, so sequences are dense). It is derived from
    /// the index and idempotent under replay, so no separate counter has to be
    /// stored or rebuilt. Local appends are not checked: the cap exists to
    /// bound what a remote peer can replicate, not to lock out the user.
    fn check_author_budget(&self, event: &SignedEvent) -> Result<()> {
        let body = &event.body;
        let state = self.read_author_state(body.guild_id, body.author)?;
        if state.next_seq >= MAX_EVENTS_PER_AUTHOR {
            return Err(CoreError::InvalidInput(format!(
                "{AUTHOR_BUDGET_ERROR}: {} has {MAX_EVENTS_PER_AUTHOR} events in commune {}",
                body.author, body.guild_id
            ))
            .into());
        }
        Ok(())
    }

    /// Refuse an event that does not extend its author's own chain.
    ///
    /// Every author has one head per guild, kept in `AUTHOR_STATE`. An event
    /// whose `prev` is not that head would fork the author's history: it is
    /// either a second event at an already-used sequence (equivocation) or a
    /// gap the peer cannot explain. Either way it is refused, and the refusal
    /// is recorded so two conflicting histories are visible instead of the
    /// first-arrived one silently winning. Records that were already in the log
    /// before this rule existed are not re-judged: recovery indexes them as it
    /// always did, and only new imports are refused.
    fn link_author_history(&self, event: &SignedEvent) -> Result<()> {
        let body = &event.body;
        let state = self.read_author_state(body.guild_id, body.author)?;
        if body.prev == state.prev {
            return Ok(());
        }

        let expected = state.prev;
        let event_id = event.id()?;
        // Best effort: a store that cannot persist the evidence should still
        // refuse the event, so the write failure is reported on stderr rather
        // than replacing the admission decision.
        if let Err(error) =
            self.record_prev_conflict(body.guild_id, body.author, expected, event_id, body)
        {
            eprintln!(
                "ovvc-store: could not record the prev conflict for author {} in commune {}: {error}",
                body.author, body.guild_id
            );
        }
        Err(CoreError::InvalidInput(format!(
            "event {} does not extend author {}'s history in commune {}: expected predecessor {}, got {}",
            event_id,
            body.author,
            body.guild_id,
            describe_event_id(expected),
            describe_event_id(body.prev)
        ))
        .into())
    }

    /// Persist the last refused `prev` link for one author.
    ///
    /// One row per author keeps the record bounded no matter how many bad
    /// events a hostile peer sends; `count` preserves how often it happened.
    fn record_prev_conflict(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        expected: Option<EventId>,
        event_id: EventId,
        body: &EventBody,
    ) -> Result<()> {
        let db = self.guild_db(guild_id)?;
        let key = author_key(guild_id, author);
        let txn = db.begin_write()?;
        let count = {
            let table = txn.open_table(AUTHOR_CONFLICT)?;
            match table.get(key.as_slice())? {
                Some(value) => postcard::from_bytes::<PrevConflict>(value.value())?.count,
                None => 0,
            }
        };
        let conflict = PrevConflict {
            guild_id,
            author,
            expected,
            prev: body.prev,
            event_id,
            seq: body.seq,
            lamport: body.lamport,
            count: count.saturating_add(1),
        };
        {
            let mut table = txn.open_table(AUTHOR_CONFLICT)?;
            let value = postcard::to_allocvec(&conflict)?;
            table.insert(key.as_slice(), value.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Everything a peer-supplied event must satisfy before it is allowed into
    /// the log. The signature was already checked by `SignedEvent::verify`.
    ///
    /// This is deliberately the same bar as a locally created event: an
    /// imported event must be well-formed *and* consistent with the guild it
    /// claims to belong to. Without this, any peer could grow the log without
    /// bound, inject events into another guild, poison the guild clock, or
    /// reference a channel that does not exist.
    fn validate_import(&self, event: &SignedEvent) -> Result<()> {
        self.validate_import_mode(event, true)
    }

    /// `validate_import` with the role gate optionally disabled.
    ///
    /// Recovery replays events that this store already accepted once, in log
    /// append order. That order is not the `(lamport, event_id)` order the
    /// role gate reasons about, and a shard loss rebuilds the role tables from
    /// the same replay, so re-deriving rights here would drop valid history.
    /// The structural and membership checks still run; only authorization is
    /// skipped, matching the existing rule that a record already on disk must
    /// not make the store impossible to open.
    fn validate_import_mode(&self, event: &SignedEvent, enforce_roles: bool) -> Result<()> {
        let body = &event.body;

        if !supported_event_version(body.version) {
            return Err(CoreError::InvalidInput(format!(
                "unsupported event version: {}",
                body.version
            ))
            .into());
        }
        if body.lamport == 0 || body.lamport == u64::MAX {
            return Err(CoreError::InvalidInput(format!(
                "invalid lamport clock: {}",
                body.lamport
            ))
            .into());
        }
        if body.seq == u64::MAX {
            return Err(CoreError::InvalidInput("invalid event sequence".to_string()).into());
        }
        // The author's first event has no predecessor; every later one does.
        // This is how local events are built, so a peer that disagrees is
        // malformed even if the signature checks out.
        if (body.seq == 0 && body.prev.is_some()) || (body.seq > 0 && body.prev.is_none()) {
            return Err(CoreError::InvalidInput(format!(
                "event sequence {} does not match its predecessor",
                body.seq
            ))
            .into());
        }
        if body.timestamp > now_unix().saturating_add(MAX_FUTURE_SKEW_SECS) {
            return Err(
                CoreError::InvalidInput("event timestamp is in the future".to_string()).into(),
            );
        }

        // An event already in the log was accepted under the rules in force
        // when it arrived. Re-syncing it must be idempotent even if a later
        // release tightened a rule (for example admitting a legacy
        // `MemberJoined` only before the roster marker): otherwise a member
        // that already holds the history can never finish a sync again.
        let event_id = event.id()?;
        if self.has_event_inner(event_id)? {
            return Ok(());
        }

        let guild = self.get_guild_inner(body.guild_id)?;
        let local_clock = self.guild_lamport_inner(body.guild_id)?;
        if local_clock != 0 {
            if body.lamport > local_clock.saturating_add(MAX_LAMPORT_JUMP) {
                return Err(CoreError::InvalidInput(format!(
                    "lamport clock {} is too far ahead of {}",
                    body.lamport, local_clock
                ))
                .into());
            }
        } else {
            // This store has never seen the guild. The first event must be its
            // creation, and its clock must be near the start: otherwise a peer
            // could park the guild clock at u64::MAX on an empty store and no
            // local event would ever be ordered after it.
            if !matches!(body.kind, EventKind::GuildCreated { .. }) {
                return Err(CoreError::InvalidInput(format!(
                    "first event for commune {} is not its creation",
                    body.guild_id
                ))
                .into());
            }
            if body.lamport > MAX_LAMPORT_JUMP {
                return Err(CoreError::InvalidInput(format!(
                    "first event for commune {} has lamport clock {}",
                    body.guild_id, body.lamport
                ))
                .into());
            }
        }

        // A guild that has adopted a roster refuses content from anybody who
        // was not on that roster at this event's position. Membership events
        // are the documented exception: their own proof (a signed admission, or
        // the author's existing roster row) is what admits them. The founder is
        // exempt too: the creation event predates its own later `MemberJoined`,
        // and the founder is the root of the guild's authority, so re-syncing
        // that history must not read as an intruder.
        let roster_established = self.roster_established_inner(body.guild_id)?;
        if !roster_established {
            log_legacy_membership(body.guild_id);
        }
        // A ban or a live timeout is checked before roster membership so a
        // restricted author is refused for the moderation reason, not a role
        // class. The event's own position decides whether the restriction was
        // already in force, so syncing content authored before the ban works.
        if guild.is_some() {
            let position = SyncCursor {
                lamport: body.lamport,
                event_id: Some(event_id),
            };
            self.check_moderation_inner(body, Some(position))?;
        }
        let founder_is_author = guild
            .as_ref()
            .is_some_and(|guild| guild.founder == body.author);
        if roster_established && !founder_is_author && !kind_is_admission_event(&body.kind) {
            let position = SyncCursor {
                lamport: body.lamport,
                event_id: Some(event_id),
            };
            if !self.author_was_member_at_inner(body.guild_id, body.author, position)? {
                return Err(CoreError::InvalidInput(format!(
                    "{ROSTER_NOT_MEMBER_ERROR}: {} is not a member of commune {} at this position",
                    body.author, body.guild_id
                ))
                .into());
            }
        }

        // Role rights come after membership (§5.3): a refusal must never tell
        // a non-member that a role exists. Rights are evaluated at this
        // event's position, not at the head, so a later revoke does not
        // retroactively refuse an earlier event (F9).
        if enforce_roles && let Some(guild) = guild.as_ref() {
            let position = SyncCursor {
                lamport: body.lamport,
                event_id: Some(event_id),
            };
            self.authorize_body(body, RoleLookup::At(position), guild.founder)?;
        }

        match &body.kind {
            EventKind::GuildCreated { name } => {
                validate_name(name, "commune name")?;
                if body.channel_id.is_some() {
                    return Err(CoreError::InvalidInput(
                        "commune creation carries a channel".to_string(),
                    )
                    .into());
                }
                // A second, conflicting creation of an existing guild is an
                // attempt to overwrite its identity. Only the founder may
                // restate it, and `claim_metadata` keeps the newer
                // `(lamport, event id)` when two peers disagree on order.
                if let Some(existing) = guild
                    && existing.founder != body.author
                {
                    return Err(CoreError::InvalidInput(format!(
                        "commune {} already belongs to another founder",
                        body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::ChannelCreated { name } => {
                validate_name(name, "channel name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "channel creation has no channel id".to_string(),
                    )
                    .into());
                };
                if let Some(existing) = self.get_channel_inner(body.guild_id, channel_id)?
                    && existing.created_by != body.author
                {
                    return Err(CoreError::InvalidInput(format!(
                        "channel {channel_id} already belongs to another creator"
                    ))
                    .into());
                }
            }
            EventKind::CategoryCreated { name } => {
                validate_name(name, "category name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(category_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "category creation has no category id".to_string(),
                    )
                    .into());
                };
                // Categories share the channel-id space but never a row: an id
                // may name either a channel or a category, never both.
                if self
                    .get_channel_inner(body.guild_id, category_id)?
                    .is_some()
                {
                    return Err(CoreError::InvalidInput(format!(
                        "channel id {category_id} is already a channel"
                    ))
                    .into());
                }
                if let Some(existing) = self.get_category_inner(body.guild_id, category_id)?
                    && existing.created_by != body.author
                {
                    return Err(CoreError::InvalidInput(format!(
                        "category {category_id} already belongs to another creator"
                    ))
                    .into());
                }
            }
            EventKind::ChannelCreatedV2 { name, kind, parent } => {
                validate_name(name, "channel name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "channel creation has no channel id".to_string(),
                    )
                    .into());
                };
                if *kind == ChannelKind::Thread {
                    return Err(CoreError::InvalidInput(
                        "a thread must name its parent message".to_string(),
                    )
                    .into());
                }
                if self
                    .get_category_inner(body.guild_id, channel_id)?
                    .is_some()
                {
                    return Err(CoreError::InvalidInput(format!(
                        "channel id {channel_id} is already a category"
                    ))
                    .into());
                }
                if let Some(existing) = self.get_channel_inner(body.guild_id, channel_id)?
                    && existing.created_by != body.author
                {
                    return Err(CoreError::InvalidInput(format!(
                        "channel {channel_id} already belongs to another creator"
                    ))
                    .into());
                }
                if let Some(parent) = parent
                    && self.get_category_inner(body.guild_id, *parent)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "category {parent} in commune {}",
                        body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::ChannelCreatedV3 {
                name,
                kind,
                parent,
                parent_message,
            } => {
                validate_name(name, "channel name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "channel creation has no channel id".to_string(),
                    )
                    .into());
                };
                if self
                    .get_category_inner(body.guild_id, channel_id)?
                    .is_some()
                {
                    return Err(CoreError::InvalidInput(format!(
                        "channel id {channel_id} is already a category"
                    ))
                    .into());
                }
                if let Some(existing) = self.get_channel_inner(body.guild_id, channel_id)?
                    && existing.created_by != body.author
                {
                    return Err(CoreError::InvalidInput(format!(
                        "channel {channel_id} already belongs to another creator"
                    ))
                    .into());
                }
                if let Some(parent) = parent
                    && self.get_category_inner(body.guild_id, *parent)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "category {parent} in commune {}",
                        body.guild_id
                    ))
                    .into());
                }
                match (kind, parent_message) {
                    (ChannelKind::Thread, Some(parent_message)) => {
                        self.validate_thread_parent_inner(body.guild_id, *parent_message)?;
                    }
                    (ChannelKind::Thread, None) => {
                        return Err(CoreError::InvalidInput(
                            "a thread must name its parent message".to_string(),
                        )
                        .into());
                    }
                    (_, Some(_)) => {
                        return Err(CoreError::InvalidInput(
                            "only a thread channel may name a parent message".to_string(),
                        )
                        .into());
                    }
                    (_, None) => {}
                }
            }
            EventKind::ChannelRenamed { target, name } => {
                validate_name(name, "channel name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "channel rename has no channel id".to_string(),
                    )
                    .into());
                };
                if channel_id != *target {
                    return Err(CoreError::InvalidInput(
                        "channel rename is carried in another channel".to_string(),
                    )
                    .into());
                }
                self.validate_channel(body.guild_id, *target)?;
            }
            EventKind::ChannelMoved { target, parent } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "channel move has no channel id".to_string(),
                    )
                    .into());
                };
                if channel_id != *target {
                    return Err(CoreError::InvalidInput(
                        "channel move is carried in another channel".to_string(),
                    )
                    .into());
                }
                self.validate_channel(body.guild_id, *target)?;
                if let Some(parent) = parent
                    && self.get_category_inner(body.guild_id, *parent)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "category {parent} in commune {}",
                        body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::MemberJoined { display_name } => {
                validate_name(display_name, "display name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                // After adoption a plain `MemberJoined` carries no admission
                // proof, so any keypair could bootstrap itself into an
                // enforcing guild. It stays readable only in a legacy log,
                // before the marker exists.
                if roster_established {
                    return Err(CoreError::InvalidInput(format!(
                        "{ADMISSION_PROOF_REQUIRED_ERROR}: {} cannot join commune {} with a pre-admission MemberJoined; a MemberJoinedV2 admission proof is required",
                        body.author, body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::MemberRenamed { display_name } => {
                validate_name(display_name, "display name")?;
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
            }
            EventKind::MemberJoinedV2 {
                display_name,
                admission,
            } => {
                validate_name(display_name, "display name")?;
                let Some(guild) = guild.as_ref() else {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                };
                // The structural proof covers version, host signature, guild,
                // invitee and expiry. It does not prove that the host is this
                // guild's founder, because any keypair can sign an invite for
                // any guild id it knows.
                admission.verify_for(body.guild_id, body.author, body.timestamp)?;
                if admission.invite.body.founder != guild.founder {
                    return Err(CoreError::InvalidInput(format!(
                        "{ADMISSION_WRONG_FOUNDER_ERROR}: invite names {}, commune {} belongs to {}",
                        admission.invite.body.founder, body.guild_id, guild.founder
                    ))
                    .into());
                }
                // A single-use code admits one author. Replaying the exact
                // event is idempotent because it names the same author; a
                // second distinct author is refused. Multi-use codes stay
                // replayable by any bearer.
                if let Some(invite_id) = admission.invite_id()
                    && let Some(existing) =
                        self.admission_for_invite_inner(body.guild_id, invite_id)?
                    && existing.single_use
                    && existing.author != body.author
                {
                    return Err(CoreError::InvalidInput(format!(
                        "{INVITE_ALREADY_USED_ERROR}: invite {} in commune {} was already redeemed by {}",
                        invite_id
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>(),
                        body.guild_id,
                        existing.author
                    ))
                    .into());
                }
                // The admission authority is durable: whoever signed the code
                // must have been on the roster at this position. In legacy
                // mode there is no roster to consult yet; the founder equality
                // above is what pins the first proof.
                if roster_established {
                    let position = SyncCursor {
                        lamport: body.lamport,
                        event_id: Some(event_id),
                    };
                    if !self.author_was_member_at_inner(
                        body.guild_id,
                        admission.invite.body.host,
                        position,
                    )? {
                        return Err(CoreError::InvalidInput(format!(
                            "{ROSTER_NOT_MEMBER_ERROR}: admission host {} was not a member of commune {} at this position",
                            admission.invite.body.host, body.guild_id
                        ))
                        .into());
                    }
                }
            }
            EventKind::MemberLeft => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
            }
            EventKind::Message { body: text } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                validate_message_text(text)?;
                let Some(channel_id) = body.channel_id else {
                    return Err(
                        CoreError::InvalidInput("message has no channel id".to_string()).into(),
                    );
                };
                if self.get_channel_inner(body.guild_id, channel_id)?.is_none() {
                    return Err(CoreError::NotFound(format!(
                        "channel {channel_id} in commune {}",
                        body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::MessageV2 {
                body: text,
                reply_to,
                mentions,
            } => {
                self.validate_message(body, text, guild.is_some(), *reply_to, mentions, &[])?;
            }
            EventKind::MessageV3 {
                body: text,
                reply_to,
                mentions,
                attachments,
            } => {
                self.validate_message(
                    body,
                    text,
                    guild.is_some(),
                    *reply_to,
                    mentions,
                    attachments,
                )?;
            }
            EventKind::MessageEdited { target, body: text } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                validate_message_text(text)?;
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "message edit has no channel id".to_string(),
                    )
                    .into());
                };
                self.validate_channel(body.guild_id, channel_id)?;
                // When the target is already local, enforce the same rules a
                // local edit must satisfy. When it is not, accept the event as
                // an orphan: the target may simply not have synced yet, and the
                // timeline fold ignores an edit whose target is missing or was
                // written by somebody else.
                if let Some(target_event) = self.get_event_inner(body.guild_id, *target)? {
                    modification_target_channel(
                        &target_event,
                        body.author,
                        Some(channel_id),
                        "message edit",
                    )?;
                }
            }
            EventKind::MessageDeleted { target } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "message deletion has no channel id".to_string(),
                    )
                    .into());
                };
                self.validate_channel(body.guild_id, channel_id)?;
                if let Some(target_event) = self.get_event_inner(body.guild_id, *target)? {
                    modification_target_channel(
                        &target_event,
                        body.author,
                        Some(channel_id),
                        "message deletion",
                    )?;
                }
            }
            EventKind::ReactionAdded { target, emoji }
            | EventKind::ReactionRemoved { target, emoji } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                validate_emoji(emoji)?;
                let Some(channel_id) = body.channel_id else {
                    return Err(
                        CoreError::InvalidInput("reaction has no channel id".to_string()).into(),
                    );
                };
                self.validate_channel(body.guild_id, channel_id)?;
                // Any member may react. When the target is local it must be a
                // message in this channel; an unknown target is accepted as an
                // orphan and shown only if the message syncs later.
                if let Some(target_event) = self.get_event_inner(body.guild_id, *target)? {
                    reaction_target_channel(&target_event, Some(channel_id), "reaction")?;
                }
            }
            EventKind::ReadUpTo { event_id } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "read marker has no channel id".to_string(),
                    )
                    .into());
                };
                self.validate_channel(body.guild_id, channel_id)?;
                if let Some(event) = self.get_event_inner(body.guild_id, *event_id)? {
                    read_marker_target(&event, channel_id)?;
                }
            }
            EventKind::MemberProfileUpdated {
                about,
                pronouns,
                links,
            } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                validate_profile(about, pronouns, links)?;
            }
            EventKind::MemberProfileUpdatedV2 {
                about,
                pronouns,
                links,
                avatar: _,
            } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                validate_profile(about, pronouns, links)?;
            }
            EventKind::DirectMessageOpened { peer, dm } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                let Some(channel_id) = body.channel_id else {
                    return Err(CoreError::InvalidInput(
                        "direct-message announcement has no channel id".to_string(),
                    )
                    .into());
                };
                self.validate_channel(body.guild_id, channel_id)?;
                // The id is a function of the pair, so a peer cannot point an
                // announcement at an arbitrary guild the recipient would then
                // join. This is also what lets the recipient recreate it.
                direct_message_target(body.author, *peer, *dm)?;
            }
            EventKind::RoleCreated {
                role_id,
                name,
                colour: _,
                position,
                permissions,
                hoist: _,
            } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                self.validate_role_definition(
                    body.guild_id,
                    role_id,
                    name,
                    *position,
                    *permissions,
                    false,
                )?;
                // The cap is checked at the head. Structural validation cannot
                // answer "how many roles existed at this event's position"
                // until the positional read API lands; at the head the answer
                // is stable for every arrival order that reaches the cap.
                if self.role_inner(body.guild_id, *role_id)?.is_none()
                    && self.role_count_inner(body.guild_id)? >= MAX_ROLES_PER_GUILD
                {
                    return Err(CoreError::InvalidInput(format!(
                        "role limit reached: commune {} already has {MAX_ROLES_PER_GUILD} roles; delete one first",
                        body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::RoleUpdated {
                role_id,
                name,
                colour: _,
                position,
                permissions,
                hoist: _,
            } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                self.validate_role_definition(
                    body.guild_id,
                    role_id,
                    name,
                    *position,
                    *permissions,
                    // `@everyone` is derived and has no creation event, but a
                    // `RoleUpdated` for it is how a guild removes a default
                    // bit (§3.4's structural rule lists `RoleCreated`, not
                    // `RoleUpdated`, among the @everyone refusals).
                    true,
                )?;
            }
            EventKind::RoleDeleted { role_id } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                if *role_id == everyone_role_id(body.guild_id) {
                    return Err(CoreError::InvalidInput(
                        "the @everyone role is implicit and cannot be deleted".to_string(),
                    )
                    .into());
                }
            }
            EventKind::RoleAssigned { role_id, .. } | EventKind::RoleRevoked { role_id, .. } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                if *role_id == everyone_role_id(body.guild_id) {
                    return Err(CoreError::InvalidInput(
                        "the @everyone role is held implicitly and cannot be assigned or revoked"
                            .to_string(),
                    )
                    .into());
                }
            }
            EventKind::CustomEmojiCreated { name, .. } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                // The name rule is identical on both write paths. Uniqueness is
                // *not* enforced here: two peers may race the same name, and
                // the store must converge on the greatest `(lamport, event_id)`
                // for either arrival order. The local write path refuses a
                // live duplicate before signing.
                validate_emoji_name(name)?;
            }
            EventKind::CustomEmojiDeleted { name } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                // A delete may arrive before its create (or after the name was
                // already deleted); it is an inert tombstone then. The name is
                // still held to the same syntax so a peer cannot store a
                // garbage key.
                validate_emoji_name(name)?;
            }
            EventKind::ChannelOverrideSet {
                role_id,
                target,
                allow,
                deny,
            } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                if Permission::has_unknown_bits(*allow) || Permission::has_unknown_bits(*deny) {
                    return Err(CoreError::InvalidInput(
                        "override names a permission bit this release does not define".to_string(),
                    )
                    .into());
                }
                if self.get_channel_inner(body.guild_id, *target)?.is_none()
                    && self.get_category_inner(body.guild_id, *target)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "override target not found: {target}"
                    ))
                    .into());
                }
                // The cap is per target and checked at the head, like the role
                // cap above: a new row is refused once the target is full, but
                // an update to an existing role's row is not.
                let existing = self.role_overrides_inner(body.guild_id, *target)?;
                if !existing.iter().any(|row| row.role_id == *role_id)
                    && existing.len() >= MAX_OVERRIDES_PER_TARGET
                {
                    return Err(CoreError::InvalidInput(format!(
                        "override limit reached: channel {target} already has {MAX_OVERRIDES_PER_TARGET} overrides; delete one first"
                    ))
                    .into());
                }
            }
            EventKind::ChannelOverrideCleared { role_id: _, target } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                if self.get_channel_inner(body.guild_id, *target)?.is_none()
                    && self.get_category_inner(body.guild_id, *target)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "override target not found: {target}"
                    ))
                    .into());
                }
            }
            EventKind::MemberKicked { target, reason } => {
                self.validate_moderation_target(body, event_id, &guild, *target, reason)?;
            }
            EventKind::MemberBanned {
                target,
                until,
                reason,
            } => {
                self.validate_moderation_target(body, event_id, &guild, *target, reason)?;
                if let Some(until) = until {
                    validate_until(*until, body.timestamp)?;
                }
            }
            EventKind::MemberTimedOut {
                target,
                until,
                reason,
            } => {
                self.validate_moderation_target(body, event_id, &guild, *target, reason)?;
                validate_until(*until, body.timestamp)?;
            }
            EventKind::MessagePurged { target, reason } => {
                if guild.is_none() {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                }
                validate_reason(reason)?;
                let Some(target_event) = self.get_event_inner(body.guild_id, *target)? else {
                    return Err(CoreError::NotFound(format!(
                        "purge target {target} in commune {}",
                        body.guild_id
                    ))
                    .into());
                };
                if !target_event.body.kind.is_message() {
                    return Err(CoreError::InvalidInput(format!(
                        "purge target {target} is not a message"
                    ))
                    .into());
                }
            }
            EventKind::OwnershipTransferred { target } => {
                let Some(guild) = guild.as_ref() else {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                };
                if guild.founder != body.author {
                    return Err(CoreError::InvalidInput(format!(
                        "only the founder of commune {} may transfer ownership",
                        body.guild_id
                    ))
                    .into());
                }
                if target == &body.author {
                    return Err(CoreError::InvalidInput(
                        "ownership cannot be transferred to its current holder".to_string(),
                    )
                    .into());
                }
                let position = SyncCursor {
                    lamport: body.lamport,
                    event_id: Some(event_id),
                };
                if !self.author_was_member_at_inner(body.guild_id, *target, position)? {
                    return Err(CoreError::InvalidInput(format!(
                        "{ROSTER_NOT_MEMBER_ERROR}: ownership target {target} was not a member of commune {} at this position",
                        body.guild_id
                    ))
                    .into());
                }
            }
            EventKind::Unknown { .. } => {
                // An event kind from a newer binary. It is signed and belongs
                // to this guild; the only structural rule that still applies
                // is that a named channel must exist, so it cannot be indexed
                // into another guild's stream. It is stored and shown to
                // nobody until a binary that knows the tag applies it.
                let Some(guild) = guild else {
                    return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
                };
                if let EventKind::Unknown { tag, payload } = &body.kind {
                    // A known kind is held to its own field limits. An unknown
                    // one would otherwise be bounded only by the 1 MiB record
                    // cap, so a single peer could replicate far more log per
                    // event than any real message carries.
                    if payload.len() > MAX_MESSAGE_BYTES {
                        return Err(CoreError::InvalidInput(format!(
                            "unknown event payload exceeds {MAX_MESSAGE_BYTES} bytes"
                        ))
                        .into());
                    }
                    if *tag == ROSTER_ADOPTED_KIND_TAG {
                        // The roster marker is a founder-only statement that
                        // the admitted set changes. It carries no channel, and
                        // its payload must be a bounded member list.
                        if body.channel_id.is_some() {
                            return Err(CoreError::InvalidInput(
                                "roster adoption carries a channel".to_string(),
                            )
                            .into());
                        }
                        if guild.founder != body.author {
                            return Err(CoreError::InvalidInput(format!(
                                "only the founder of commune {} may adopt its roster",
                                body.guild_id
                            ))
                            .into());
                        }
                        if roster_adoption_from(body, event.id()?, payload)?.is_none() {
                            return Err(CoreError::InvalidInput(
                                "roster adoption marker is malformed".to_string(),
                            )
                            .into());
                        }
                        return Ok(());
                    }
                }
                if let Some(channel_id) = body.channel_id {
                    self.validate_channel(body.guild_id, channel_id)?;
                }
            }
            EventKind::FriendRequested { peer } | EventKind::FriendResponded { peer, .. } => {
                if *peer == body.author {
                    return Err(CoreError::InvalidInput(
                        "a friend event cannot name its own author".to_string(),
                    )
                    .into());
                }
                let channel_id = body.channel_id.ok_or_else(|| {
                    CoreError::InvalidInput("a friend event carries no channel".to_string())
                })?;
                self.validate_channel(body.guild_id, channel_id)?;
            }
        }

        Ok(())
    }

    /// A referenced channel must exist in the same guild. Channel ids are
    /// global-capable, so the guild check is what stops an event from one guild
    /// being indexed into another's channel stream.
    fn validate_channel(&self, guild_id: GuildId, channel_id: ChannelId) -> Result<()> {
        if self.get_channel_inner(guild_id, channel_id)?.is_none() {
            return Err(
                CoreError::NotFound(format!("channel {channel_id} in commune {guild_id}")).into(),
            );
        }
        Ok(())
    }

    /// The structural rules a role definition must satisfy (§3.4).
    ///
    /// `allow_everyone` is set only for `RoleUpdated`: `@everyone` is derived
    /// and cannot be created, deleted or assigned, but it is the row a guild
    /// edits to change its base bits.
    fn validate_role_definition(
        &self,
        guild_id: GuildId,
        role_id: &RoleId,
        name: &str,
        position: u32,
        permissions: u64,
        allow_everyone: bool,
    ) -> Result<()> {
        if *role_id == everyone_role_id(guild_id) && !allow_everyone {
            return Err(CoreError::InvalidInput(
                "the @everyone role is implicit and cannot be defined".to_string(),
            )
            .into());
        }
        validate_role_name(name)?;
        if position > MAX_ROLE_POSITION {
            return Err(CoreError::InvalidInput(format!(
                "role position {position} exceeds {MAX_ROLE_POSITION}"
            ))
            .into());
        }
        if Permission::has_unknown_bits(permissions) {
            return Err(CoreError::InvalidInput(
                "role names a permission bit this release does not define".to_string(),
            )
            .into());
        }
        Ok(())
    }

    /// The structural rules shared by every moderation kind that names an
    /// author (§3.4): not the author themselves, on the roster at this
    /// position, and a bounded display-safe reason.
    fn validate_moderation_target(
        &self,
        body: &EventBody,
        event_id: EventId,
        guild: &Option<GuildMeta>,
        target: AuthorId,
        reason: &str,
    ) -> Result<()> {
        if guild.is_none() {
            return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
        }
        if target == body.author {
            return Err(CoreError::InvalidInput(
                "a moderation event cannot name its own author".to_string(),
            )
            .into());
        }
        validate_reason(reason)?;
        let position = SyncCursor {
            lamport: body.lamport,
            event_id: Some(event_id),
        };
        if !self.author_was_member_at_inner(body.guild_id, target, position)? {
            return Err(CoreError::InvalidInput(format!(
                "{ROSTER_NOT_MEMBER_ERROR}: moderation target {target} was not a member of commune {} at this position",
                body.guild_id
            ))
            .into());
        }
        Ok(())
    }

    /// The ban row recorded for `author`, if any.
    fn ban_row_inner(&self, guild_id: GuildId, author: AuthorId) -> Result<Option<BanRow>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(BANS)?;
        let Some(value) = table.get(ban_key(guild_id, author).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    /// The timeout row recorded for `author`, if any.
    fn timeout_row_inner(&self, guild_id: GuildId, author: AuthorId) -> Result<Option<TimeoutRow>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(TIMEOUTS)?;
        let Some(value) = table.get(timeout_key(guild_id, author).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    /// Whether a live ban applies to an event at `position`.
    ///
    /// `position = None` is a local write at the head, which is always after
    /// every recorded event. An import passes the event's own
    /// `(lamport, event_id)`, so content authored before the ban still imports
    /// and only later content is refused. `until: None` is indefinite; an
    /// expired `until` stops applying.
    fn ban_applies_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        position: Option<SyncCursor>,
        now: u64,
    ) -> Result<bool> {
        let Some(row) = self.ban_row_inner(guild_id, author)? else {
            return Ok(false);
        };
        if row.until.is_some_and(|until| now >= until) {
            return Ok(false);
        }
        let Some(position) = position else {
            return Ok(true);
        };
        let Some(event_id) = position.event_id else {
            return Ok(true);
        };
        Ok((row.lamport, row.event_id) < (position.lamport, event_id))
    }

    /// Whether a live timeout applies to content authored at `timestamp`.
    ///
    /// The event's signed timestamp is what decides "was this written during
    /// the timeout", so two peers agree without sharing a wall clock. An
    /// expired deadline stops applying, and an event authored before the
    /// timeout event is not refused.
    fn timeout_applies_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        timestamp: u64,
        position: Option<SyncCursor>,
    ) -> Result<bool> {
        let Some(row) = self.timeout_row_inner(guild_id, author)? else {
            return Ok(false);
        };
        if timestamp >= row.until {
            return Ok(false);
        }
        let Some(position) = position else {
            return Ok(true);
        };
        let Some(event_id) = position.event_id else {
            return Ok(true);
        };
        Ok((row.lamport, row.event_id) < (position.lamport, event_id))
    }

    /// Whether `kind` is content a timeout suppresses.
    ///
    /// Reads (`ReadUpTo`), membership and moderation actions stay available;
    /// a timed-out member can still open the guild, read history and leave.
    fn kind_is_timed_out_content(kind: &EventKind) -> bool {
        matches!(
            kind,
            EventKind::Message { .. }
                | EventKind::MessageV2 { .. }
                | EventKind::MessageV3 { .. }
                | EventKind::MessageEdited { .. }
                | EventKind::MessageDeleted { .. }
                | EventKind::ReactionAdded { .. }
                | EventKind::ReactionRemoved { .. }
        )
    }

    /// The moderation-state gate shared by the import and local write paths.
    ///
    /// A ban refuses every later event from its target, including a rejoin,
    /// until it expires. A timeout refuses only new content, so reading still
    /// works. The check runs before the role gate so a banned or timed-out
    /// author is refused for the right reason rather than with a role class.
    fn check_moderation_inner(&self, body: &EventBody, position: Option<SyncCursor>) -> Result<()> {
        if matches!(body.kind, EventKind::GuildCreated { .. }) {
            return Ok(());
        }
        let now = now_unix();
        if self.ban_applies_inner(body.guild_id, body.author, position, now)? {
            return Err(CoreError::InvalidInput(format!(
                "banned from commune {}: {} may not write until the ban is lifted or expires",
                body.guild_id, body.author
            ))
            .into());
        }
        if Self::kind_is_timed_out_content(&body.kind)
            && self.timeout_applies_inner(body.guild_id, body.author, body.timestamp, position)?
        {
            return Err(CoreError::InvalidInput(format!(
                "timed out in commune {}: {} may not post until the timeout expires",
                body.guild_id, body.author
            ))
            .into());
        }
        Ok(())
    }

    /// The caller-visible moderation state, filtered to actions in force.
    fn moderation_state_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> Result<ModerationState> {
        let now = now_unix();
        let ban = self
            .ban_row_inner(guild_id, author)?
            .filter(|row| row.until.is_none_or(|until| now < until))
            .map(|row| BanStatus {
                until: row.until,
                reason: row.reason,
            });
        let timeout = self
            .timeout_row_inner(guild_id, author)?
            .filter(|row| now < row.until)
            .map(|row| TimeoutStatus {
                until: row.until,
                reason: row.reason,
            });
        Ok(ModerationState { ban, timeout })
    }
    fn role_inner(&self, guild_id: GuildId, role_id: RoleId) -> Result<Option<Role>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROLES)?;
        let Some(value) = table.get(role_key(guild_id, role_id).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    /// How many live role definitions this guild's shard holds.
    fn role_count_inner(&self, guild_id: GuildId) -> Result<usize> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROLES)?;
        let prefix = guild_id.as_bytes();
        let mut count = 0usize;
        for item in table.range::<&[u8]>(prefix.as_slice()..)? {
            let (key, _) = item?;
            if !key.value().starts_with(prefix) {
                break;
            }
            count += 1;
        }
        Ok(count)
    }

    /// The roles the head state says `author` holds. `@everyone` is implicit
    /// and is not a row, so a caller building a permission view adds it.
    fn role_ids_of_inner(&self, guild_id: GuildId, author: AuthorId) -> Result<Vec<RoleId>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROLE_ASSIGN)?;
        let prefix = author_key(guild_id, author);
        let mut roles = Vec::new();
        for item in table.range::<&[u8]>(prefix.as_slice()..)? {
            let (key, _) = item?;
            let key = key.value();
            if !key.starts_with(prefix.as_slice()) {
                break;
            }
            if key.len() != 80 {
                continue;
            }
            roles.push(RoleId::from_slice(&key[64..80])?);
        }
        Ok(roles)
    }

    /// Every override set on one channel or category, in role-id order.
    fn role_overrides_inner(
        &self,
        guild_id: GuildId,
        target: ChannelId,
    ) -> Result<Vec<RoleOverride>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROLE_OVERRIDE)?;
        let prefix = channel_key(guild_id, target);
        let mut overrides = Vec::new();
        for item in table.range::<&[u8]>(prefix.as_slice()..)? {
            let (key, value) = item?;
            if !key.value().starts_with(prefix.as_slice()) {
                break;
            }
            overrides.push(postcard::from_bytes(value.value())?);
        }
        Ok(overrides)
    }

    /// Whether `author` held `role_id` strictly before `position` (§5.2).
    ///
    /// Mirrors `author_was_member_at_inner`: the answer is the last grant or
    /// revoke below the position, so a revoke does not retroactively change
    /// what an earlier event was allowed to do.
    #[cfg(test)]
    fn role_granted_at_inner(
        &self,
        guild_id: GuildId,
        role_id: RoleId,
        author: AuthorId,
        position: SyncCursor,
    ) -> Result<bool> {
        let Some(event_id) = position.event_id else {
            return Ok(false);
        };
        if position.lamport == 0 {
            return Ok(false);
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROLE_HISTORY)?;
        let prefix = role_history_prefix(guild_id, role_id, author);
        let mut end = prefix.clone();
        end.extend_from_slice(&position.lamport.to_be_bytes());
        end.extend_from_slice(event_id.as_bytes());
        let mut entries = table
            .range::<&[u8]>(prefix.as_slice()..end.as_slice())?
            .rev();
        let Some(item) = entries.next() else {
            return Ok(false);
        };
        let (_, value) = item?;
        Ok(value.value().first() == Some(&1))
    }

    /// The roles `author` holds at `lookup`, including the implicit
    /// `@everyone` role (§2.3).
    ///
    /// Role *assignments* are positional when `lookup` is `At` (they have a
    /// `ROLE_HISTORY` timeline). Role *definitions* are read at the head:
    /// stage 1 stores only the current `ROLES` row, so the definition as it
    /// stood at an arbitrary position cannot be reconstructed. That is a
    /// recorded limitation of this stage (see the report), not a silent
    /// choice.
    ///
    /// `@everyone` is materialised as `DEFAULT_EVERYONE` unless a
    /// `RoleUpdated` row for it exists, so a guild with no role events behaves
    /// exactly as it did before roles (§4.4).
    fn roles_held_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        lookup: RoleLookup,
    ) -> Result<Vec<Role>> {
        let everyone_id = everyone_role_id(guild_id);
        let everyone = match self.role_inner(guild_id, everyone_id)? {
            Some(role) => role,
            None => Role {
                id: everyone_id,
                name: "@everyone".to_string(),
                colour: 0,
                position: 0,
                permissions: DEFAULT_EVERYONE,
                hoist: false,
            },
        };
        let mut assigned = Vec::new();
        for role_id in self.role_ids_held_inner(guild_id, author, lookup)? {
            if role_id == everyone_id {
                continue;
            }
            // A deleted role's row is gone; its assignment stays and is inert
            // (§2.4 rule 3), so it contributes nothing here.
            if let Some(role) = self.role_inner(guild_id, role_id)? {
                assigned.push(role);
            }
        }
        Ok(roles_of(guild_id, everyone, assigned))
    }

    fn role_ids_held_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        lookup: RoleLookup,
    ) -> Result<Vec<RoleId>> {
        match lookup {
            RoleLookup::Head => self.role_ids_of_inner(guild_id, author),
            RoleLookup::At(position) => self.role_ids_held_at_inner(guild_id, author, position),
        }
    }

    /// Every role `author` held strictly before `position` (§5.2).
    ///
    /// This scans the guild's `ROLE_HISTORY` because the table is keyed
    /// `(guild, role, author, lamport, event_id)` and an author is not a
    /// prefix: answering "what did this author hold" without a second index
    /// means walking the guild's role timeline once. It is deliberately only
    /// on the import path; the local gate uses the cheap head `ROLE_ASSIGN`
    /// prefix and the transport runs after its per-peer budget.
    fn role_ids_held_at_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        position: SyncCursor,
    ) -> Result<Vec<RoleId>> {
        if position.event_id.is_none() {
            return Ok(Vec::new());
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROLE_HISTORY)?;
        let prefix = guild_id.as_bytes();
        let mut held: BTreeMap<RoleId, bool> = BTreeMap::new();
        for item in table.range::<&[u8]>(prefix.as_slice()..)? {
            let (key, value) = item?;
            let key = key.value();
            if !key.starts_with(prefix) {
                break;
            }
            // guild(32) || role(16) || author(32) || lamport(8) || event_id(32)
            if key.len() != 120 || &key[48..80] != author.as_bytes() {
                continue;
            }
            let role_id = RoleId::from_slice(&key[32..48])?;
            let lamport = u64::from_be_bytes(
                key[80..88]
                    .try_into()
                    .expect("role history key length is checked above"),
            );
            let event_id = EventId::from_slice(&key[88..120])?;
            if !position.is_strictly_before(lamport, event_id) {
                continue;
            }
            // Keys for one (role, author) pair ascend, so the last one seen
            // below the position is the answer.
            held.insert(role_id, value.value().first() == Some(&1));
        }
        Ok(held
            .into_iter()
            .filter_map(|(role_id, granted)| granted.then_some(role_id))
            .collect())
    }

    /// The parent category of a channel, for override precedence (§2.5 step 5).
    fn channel_parent_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<ChannelId>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CHANNEL_LAYOUT)?;
        let Some(value) = table.get(channel_key(guild_id, channel_id).as_slice())? else {
            return Ok(None);
        };
        Ok(postcard::from_bytes::<ChannelLayout>(value.value())?.parent)
    }

    /// The channel a thread hangs off, or `None` for an ordinary channel.
    fn thread_parent_channel_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<ChannelId>> {
        let Some(parent_message) = self.thread_parent_message_inner(guild_id, channel_id)? else {
            return Ok(None);
        };
        Ok(self
            .get_event_inner(guild_id, parent_message)?
            .and_then(|event| event.body.channel_id))
    }

    /// The level above `channel` in the permission compute order.
    ///
    /// For an ordinary channel this is its category. A thread inherits its
    /// parent channel's permissions instead, so the parent channel is the
    /// "category" level and the thread's own overrides are the channel level.
    fn permission_category_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<ChannelId>> {
        if let Some(parent) = self.thread_parent_channel_inner(guild_id, channel_id)? {
            return Ok(Some(parent));
        }
        self.channel_parent_inner(guild_id, channel_id)
    }

    /// Every override that applies to `channel` and its category.
    ///
    /// A thread is its own override target, but it inherits the parent
    /// channel's and the parent channel's category's overrides. Those are
    /// retargeted onto the parent channel, which is the level
    /// [`Self::permission_category_inner`] hands to the pure function, so they
    /// apply before the thread's own overrides and the thread can re-allow a
    /// denied bit. Combining two inherited levels in one pass makes deny win
    /// across both instead of ordering parent over category; that is stated
    /// here because the pure function has exactly two levels by design.
    fn overrides_for_inner(
        &self,
        guild_id: GuildId,
        channel: Option<ChannelId>,
        category: Option<ChannelId>,
    ) -> Result<Vec<RoleOverride>> {
        let Some(channel) = channel else {
            return Ok(Vec::new());
        };
        let mut overrides = self.role_overrides_inner(guild_id, channel)?;
        if let Some(category) = category {
            overrides.extend(self.role_overrides_inner(guild_id, category)?);
        }
        if let Some(parent_channel) = self.thread_parent_channel_inner(guild_id, channel)?
            && category == Some(parent_channel)
        {
            let mut inherited = Vec::new();
            if let Some(thread_category) = self.channel_parent_inner(guild_id, channel)? {
                inherited.extend(self.role_overrides_inner(guild_id, thread_category)?);
            }
            if let Some(parent_category) = self.channel_parent_inner(guild_id, parent_channel)? {
                inherited.extend(self.role_overrides_inner(guild_id, parent_category)?);
            }
            for mut role_override in inherited {
                role_override.target = parent_channel;
                overrides.push(role_override);
            }
        }
        Ok(overrides)
    }

    /// The full role context and per-kind facts for one event body.
    ///
    /// Shared by the import gate and the local gate so the two cannot drift
    /// apart (§5.1, F7).
    fn authorize_body(
        &self,
        body: &EventBody,
        lookup: RoleLookup,
        founder: AuthorId,
    ) -> Result<()> {
        let guild_id = body.guild_id;
        let author = body.author;
        // No `OwnershipTransferred` writer exists in v1 (decision Q6b). The
        // tag stays decodable and recovery replays an old event through
        // `validate_import_mode(.., false)`, but a *new* event is refused here
        // on both the local and import paths. Placing this before the founder
        // floor is deliberate: even the founder has no writer in this release.
        if matches!(body.kind, EventKind::OwnershipTransferred { .. }) {
            return Err(CoreError::InvalidInput(OWNERSHIP_NOT_IN_RELEASE.to_string()).into());
        }
        let roles = self.roles_held_inner(guild_id, author, lookup)?;
        let (mut channel, mut category) = match body.channel_id {
            Some(channel_id) => (
                Some(channel_id),
                self.permission_category_inner(guild_id, channel_id)?,
            ),
            None => (None, None),
        };
        // The thread does not have a layout or parent row yet while its own
        // creation event is being authorized, so evaluate `CREATE_THREADS` on
        // the parent channel. That is what makes a parent-channel deny apply to
        // opening a thread, and it matches the inheritance rule every later
        // message in the thread gets.
        if let EventKind::ChannelCreatedV3 {
            kind: ChannelKind::Thread,
            parent_message: Some(parent_message),
            ..
        } = &body.kind
            && let Some(parent_channel) = self
                .get_event_inner(guild_id, *parent_message)?
                .and_then(|event| event.body.channel_id)
        {
            channel = Some(parent_channel);
            category = self.channel_parent_inner(guild_id, parent_channel)?;
        }
        let overrides = self.overrides_for_inner(guild_id, channel, category)?;

        let mut target_role: Option<Role> = None;
        let mut prior_role: Option<Role> = None;
        let mut owns_target: Option<bool> = None;
        let mut moderation: Option<ModerationTarget> = None;
        match &body.kind {
            EventKind::RoleCreated {
                role_id,
                name,
                colour,
                position,
                permissions,
                hoist,
            } => {
                prior_role = self.role_inner(guild_id, *role_id)?;
                target_role = Some(Role {
                    id: *role_id,
                    name: name.clone(),
                    colour: *colour,
                    position: *position,
                    permissions: *permissions,
                    hoist: *hoist,
                });
            }
            EventKind::RoleUpdated {
                role_id,
                name,
                colour,
                position,
                permissions,
                hoist,
            } => {
                prior_role = self.role_inner(guild_id, *role_id)?;
                target_role = Some(Role {
                    id: *role_id,
                    name: name.clone(),
                    colour: *colour,
                    position: *position,
                    permissions: *permissions,
                    hoist: *hoist,
                });
            }
            EventKind::RoleDeleted { role_id } => {
                prior_role = self.role_inner(guild_id, *role_id)?;
            }
            EventKind::RoleAssigned { role_id, .. } | EventKind::RoleRevoked { role_id, .. } => {
                target_role = self.role_inner(guild_id, *role_id)?;
            }
            EventKind::MessageEdited { target, .. } => {
                owns_target = self
                    .get_event_inner(guild_id, *target)?
                    .map(|event| event.body.author == author);
            }
            EventKind::MessageDeleted { target } => {
                owns_target = self
                    .get_event_inner(guild_id, *target)?
                    .map(|event| event.body.author == author);
            }
            EventKind::MemberKicked { target, .. }
            | EventKind::MemberBanned { target, .. }
            | EventKind::MemberTimedOut { target, .. } => {
                let target_roles = self.roles_held_inner(guild_id, *target, lookup)?;
                moderation = Some(ModerationTarget {
                    is_founder: *target == founder,
                    highest: highest_rank(guild_id, &target_roles),
                });
            }
            _ => {}
        }

        let facts = AuthorizeFacts {
            target_role: target_role.as_ref(),
            prior_role: prior_role.as_ref(),
            owns_target,
            target: moderation,
        };
        authorize(
            &body.kind, guild_id, founder, author, &roles, &overrides, channel, category, &facts,
        )
        .map_err(|denied| CoreError::InvalidInput(denied.to_string()).into())
    }

    /// The local write gate (§5.1): the same authorization bar as an import,
    /// evaluated at the head.
    ///
    /// Membership is checked first, mirroring `validate_import`, so a
    /// non-member's write is refused with the membership error rather than
    /// with a permission class. `append_new_event` used to skip this
    /// entirely, which let a frontend or plugin sign an event the import gate
    /// would refuse (F7).
    fn authorize_local_inner(&self, body: &EventBody) -> Result<()> {
        let Some(guild) = self.get_guild_inner(body.guild_id)? else {
            // A guild's creation event is what records its founder, so there
            // is nothing to authorize against yet. Any other kind for an
            // unknown guild is malformed.
            if matches!(body.kind, EventKind::GuildCreated { .. }) {
                return Ok(());
            }
            return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
        };
        // The same moderation-state gate the import path runs. A local caller
        // cannot append what a peer would refuse just because it holds the
        // identity.
        self.check_moderation_inner(body, None)?;
        if !kind_is_admission_event(&body.kind)
            && body.author != guild.founder
            && self.roster_established_inner(body.guild_id)?
            && !self.author_was_member_at_inner(
                body.guild_id,
                body.author,
                SyncCursor {
                    lamport: u64::MAX,
                    event_id: Some(EventId([0xff; 32])),
                },
            )?
        {
            return Err(CoreError::InvalidInput(format!(
                "{ROSTER_NOT_MEMBER_ERROR}: {} is not a member of commune {} at the head of its log",
                body.author, body.guild_id
            ))
            .into());
        }
        self.authorize_body(body, RoleLookup::Head, guild.founder)
    }

    /// Map one [`RoleWrite`] to the signed event the log carries.
    ///
    /// The structural checks run here, before [`Self::append_new_event`],
    /// because the local gate authorizes an event but does not re-run
    /// `validate_import`'s structural rules. That keeps a local write to the
    /// same bar an import meets for field limits, unknown bits, `@everyone`
    /// and override-target existence. Everything authorization-shaped is left
    /// to the ordinary local gate, so this path cannot diverge from import.
    fn append_role_write_inner(
        &mut self,
        guild_id: GuildId,
        write: RoleWrite,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let kind = match write {
            RoleWrite::Create {
                name,
                colour,
                position,
                permissions,
            } => {
                let name = validate_role_name(&name)?.to_string();
                let role_id = random_role_id(guild_id);
                self.validate_role_definition(
                    guild_id,
                    &role_id,
                    &name,
                    position,
                    permissions,
                    false,
                )?;
                if self.role_count_inner(guild_id)? >= MAX_ROLES_PER_GUILD {
                    return Err(CoreError::InvalidInput(format!(
                        "role limit reached: commune {guild_id} already has {MAX_ROLES_PER_GUILD} roles; delete one first"
                    ))
                    .into());
                }
                EventKind::RoleCreated {
                    role_id,
                    name,
                    colour,
                    position,
                    permissions,
                    hoist: false,
                }
            }
            RoleWrite::Update {
                role_id,
                name,
                colour,
                position,
                permissions,
            } => {
                let name = validate_role_name(&name)?.to_string();
                self.validate_role_definition(
                    guild_id,
                    &role_id,
                    &name,
                    position,
                    permissions,
                    // `@everyone` has no creation event; editing it is how a
                    // guild changes its base bits. The gate still refuses a
                    // non-founder edit.
                    true,
                )?;
                // `hoist` is rendering-only and not writable in v1, so an
                // update keeps the stored value instead of un-hoisting a role
                // that an imported event hoisted.
                let hoist = self
                    .role_inner(guild_id, role_id)?
                    .map(|role| role.hoist)
                    .unwrap_or(false);
                EventKind::RoleUpdated {
                    role_id,
                    name,
                    colour,
                    position,
                    permissions,
                    hoist,
                }
            }
            RoleWrite::Delete { role_id } => {
                if role_id == everyone_role_id(guild_id) {
                    return Err(CoreError::InvalidInput(
                        "the @everyone role is implicit and cannot be deleted".to_string(),
                    )
                    .into());
                }
                EventKind::RoleDeleted { role_id }
            }
            RoleWrite::Assign { role_id, target } => {
                if role_id == everyone_role_id(guild_id) {
                    return Err(CoreError::InvalidInput(
                        "the @everyone role is held implicitly and cannot be assigned or revoked"
                            .to_string(),
                    )
                    .into());
                }
                EventKind::RoleAssigned { role_id, target }
            }
            RoleWrite::Revoke { role_id, target } => {
                if role_id == everyone_role_id(guild_id) {
                    return Err(CoreError::InvalidInput(
                        "the @everyone role is held implicitly and cannot be assigned or revoked"
                            .to_string(),
                    )
                    .into());
                }
                EventKind::RoleRevoked { role_id, target }
            }
            RoleWrite::OverrideSet {
                role_id,
                target_channel,
                allow,
                deny,
            } => {
                if Permission::has_unknown_bits(allow) || Permission::has_unknown_bits(deny) {
                    return Err(CoreError::InvalidInput(
                        "override names a permission bit this release does not define".to_string(),
                    )
                    .into());
                }
                if self.get_channel_inner(guild_id, target_channel)?.is_none()
                    && self.get_category_inner(guild_id, target_channel)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "override target not found: {target_channel}"
                    ))
                    .into());
                }
                // A new override row is capped per target; updating an existing
                // role's override is always allowed, otherwise a guild at the
                // cap could never edit one.
                let existing = self.role_overrides_inner(guild_id, target_channel)?;
                if !existing.iter().any(|row| row.role_id == role_id)
                    && existing.len() >= MAX_OVERRIDES_PER_TARGET
                {
                    return Err(CoreError::InvalidInput(format!(
                        "override limit reached: channel {target_channel} already has {MAX_OVERRIDES_PER_TARGET} overrides; delete one first"
                    ))
                    .into());
                }
                EventKind::ChannelOverrideSet {
                    role_id,
                    target: target_channel,
                    // A bit in both masks is a deny: clear it from allow so
                    // the signed event and the stored row are canonical.
                    allow: allow & !deny,
                    deny,
                }
            }
            RoleWrite::OverrideClear {
                role_id,
                target_channel,
            } => {
                if self.get_channel_inner(guild_id, target_channel)?.is_none()
                    && self.get_category_inner(guild_id, target_channel)?.is_none()
                {
                    return Err(CoreError::NotFound(format!(
                        "override target not found: {target_channel}"
                    ))
                    .into());
                }
                EventKind::ChannelOverrideCleared {
                    role_id,
                    target: target_channel,
                }
            }
        };
        // The local write gate signs and authorizes this exactly as it would
        // an imported event: membership, `MANAGE_ROLES`, rank, permission
        // subset, `@everyone` and unknown-bit hygiene all run there.
        self.append_new_event(guild_id, None, kind, identity)
    }

    /// Map one [`EmojiWrite`] to the signed event the log carries.
    ///
    /// The name rule and the live-duplicate check run here, before
    /// [`Self::append_new_event`], because the local gate authorizes an event
    /// but does not re-run `validate_import`'s structural rules. Authorization
    /// (the `MANAGE_EXPRESSIONS` bit and the founder floor) stays in the
    /// ordinary local gate, so this path cannot diverge from import.
    fn append_emoji_write_inner(
        &mut self,
        guild_id: GuildId,
        write: EmojiWrite,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let kind = match write {
            EmojiWrite::Create {
                name,
                image,
                animated,
                kind,
            } => {
                validate_emoji_name(&name)?;
                // A live name is a duplicate; a tombstoned name was removed
                // from the table, so re-creating it is exactly how a guild
                // replaces an emoji of the same name.
                if self.emoji_row_inner(guild_id, &name)?.is_some() {
                    return Err(
                        CoreError::InvalidInput(format!("{EMOJI_NAME_TAKEN}: {name}")).into(),
                    );
                }
                EventKind::CustomEmojiCreated {
                    name,
                    image,
                    animated,
                    kind,
                }
            }
            EmojiWrite::Delete { name } => {
                validate_emoji_name(&name)?;
                if self.emoji_row_inner(guild_id, &name)?.is_none() {
                    return Err(CoreError::NotFound(format!("{EMOJI_NOT_FOUND}: {name}")).into());
                }
                EventKind::CustomEmojiDeleted { name }
            }
        };
        // The local gate signs and authorizes this exactly as it would an
        // imported event: membership and `MANAGE_EXPRESSIONS` run there.
        self.append_new_event(guild_id, None, kind, identity)
    }

    /// One live emoji row, or `None` when the name is absent or tombstoned.
    fn emoji_row_inner(&self, guild_id: GuildId, name: &str) -> Result<Option<EmojiRow>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CUSTOM_EMOJI)?;
        match table.get(emoji_key(guild_id, name).as_slice())? {
            Some(value) => Ok(Some(postcard::from_bytes(value.value())?)),
            None => Ok(None),
        }
    }

    /// Every live emoji in one guild, in name order.
    fn list_emojis_inner(&self, guild_id: GuildId) -> Result<Vec<CustomEmoji>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CUSTOM_EMOJI)?;
        let prefix = guild_id.as_bytes();
        let mut emojis = Vec::new();
        for item in table.range::<&[u8]>(prefix.as_slice()..)? {
            let (key, value) = item?;
            let key = key.value();
            if !key.starts_with(prefix) {
                break;
            }
            // A key shorter than the guild prefix plus at least the two-byte
            // minimum name cannot be a row this store wrote; skip it rather
            // than fail the whole list.
            if key.len() <= prefix.len() + 1 {
                continue;
            }
            let name = std::str::from_utf8(&key[prefix.len()..])
                .map_err(|_| CoreError::InvalidInput("emoji name is not UTF-8".to_string()))?;
            let row: EmojiRow = postcard::from_bytes(value.value())?;
            emojis.push(row.into_public(guild_id, name.to_string()));
        }
        Ok(emojis)
    }

    /// Map one [`ModerationAction`] to the signed event the log carries.
    ///
    /// The structural checks that `validate_import` applies to a peer event
    /// run here too, because the local gate authorizes but does not re-run
    /// them. Authorization (the action's bit, rank and the founder protection)
    /// stays in the ordinary local gate, so this path cannot diverge from the
    /// import path.
    fn append_moderation_inner(
        &mut self,
        guild_id: GuildId,
        action: ModerationAction,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let author = identity.author_id();
        let timestamp = now_unix();
        let kind = match action {
            ModerationAction::Kick { target, reason } => {
                self.validate_local_moderation_target(guild_id, author, target, &reason)?;
                EventKind::MemberKicked { target, reason }
            }
            ModerationAction::Ban {
                target,
                until,
                reason,
            } => {
                self.validate_local_moderation_target(guild_id, author, target, &reason)?;
                if let Some(until) = until {
                    validate_until(until, timestamp)?;
                }
                EventKind::MemberBanned {
                    target,
                    until,
                    reason,
                }
            }
            ModerationAction::Timeout {
                target,
                until,
                reason,
            } => {
                self.validate_local_moderation_target(guild_id, author, target, &reason)?;
                validate_until(until, timestamp)?;
                EventKind::MemberTimedOut {
                    target,
                    until,
                    reason,
                }
            }
            ModerationAction::Purge { target, reason } => {
                validate_reason(&reason)?;
                let Some(target_event) = self.get_event_inner(guild_id, target)? else {
                    return Err(CoreError::NotFound(format!(
                        "purge target {target} in commune {guild_id}"
                    ))
                    .into());
                };
                if !target_event.body.kind.is_message() {
                    return Err(CoreError::InvalidInput(format!(
                        "purge target {target} is not a message"
                    ))
                    .into());
                }
                EventKind::MessagePurged { target, reason }
            }
        };
        let channel_id = match &kind {
            EventKind::MessagePurged { target, .. } => self
                .get_event_inner(guild_id, *target)?
                .and_then(|event| event.body.channel_id),
            _ => None,
        };
        self.append_new_event_at(guild_id, channel_id, kind, timestamp, identity)
    }

    /// The local form of [`Self::validate_moderation_target`].
    ///
    /// The event id is not known before signing, so the position is the head
    /// of the log: a target already kicked or banned is not on the roster and
    /// is refused, exactly as a later import would refuse the same action.
    fn validate_local_moderation_target(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        target: AuthorId,
        reason: &str,
    ) -> Result<()> {
        if target == author {
            return Err(CoreError::InvalidInput(
                "a moderation event cannot name its own author".to_string(),
            )
            .into());
        }
        validate_reason(reason)?;
        let at_head = SyncCursor {
            lamport: u64::MAX,
            event_id: Some(EventId([0xff; 32])),
        };
        if !self.author_was_member_at_inner(guild_id, target, at_head)? {
            return Err(CoreError::InvalidInput(format!(
                "{ROSTER_NOT_MEMBER_ERROR}: moderation target {target} is not a member of commune {guild_id} at the head of its log"
            ))
            .into());
        }
        Ok(())
    }

    /// Whether `viewer` can see any message (or profile) that names
    /// `attachment`.
    ///
    /// There is no attachment→channel index in v1, so this is a conservative
    /// scan of the guild log. It stops at the first reference the viewer can
    /// see. A profile avatar is guild-level and therefore visible to every
    /// member. A message reference counts only when the viewer holds
    /// `VIEW_CHANNEL` on the message's channel. If no visible reference exists,
    /// the attachment is refused even when the bytes are local.
    fn attachment_visible_to_inner(
        &self,
        guild_id: GuildId,
        viewer: AuthorId,
        attachment: AttachmentId,
    ) -> Result<bool> {
        let mut visible_channels: HashMap<ChannelId, bool> = HashMap::new();
        let mut from = SyncCursor::start();
        loop {
            let page = self.events_after_inner(guild_id, from, 500, 8 * 1024 * 1024)?;
            for event in &page.events {
                // A profile avatar is not attached to a channel; every member
                // may see the profile, so a reference there is visible.
                if let EventKind::MemberProfileUpdatedV2 { avatar, .. } = &event.body.kind
                    && *avatar == attachment
                {
                    return Ok(true);
                }
                if !event
                    .body
                    .kind
                    .attachments()
                    .iter()
                    .any(|announced| announced.hash == attachment)
                {
                    continue;
                }
                let Some(channel_id) = event.body.channel_id else {
                    return Ok(true);
                };
                let visible = match visible_channels.get(&channel_id) {
                    Some(visible) => *visible,
                    None => {
                        let visible =
                            self.permissions_at_inner(guild_id, viewer, Some(channel_id))?
                                & Permission::VIEW_CHANNEL
                                != 0;
                        visible_channels.insert(channel_id, visible);
                        visible
                    }
                };
                if visible {
                    return Ok(true);
                }
            }
            if !page.more {
                return Ok(false);
            }
            from = SyncCursor::after(page.events.last().expect("non-empty page"))?;
        }
    }

    /// The read side of the role gate, used by the transport for requests that
    /// have no event to authorize (§5.3: `Control`, `Media`).
    fn permissions_at_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        channel: Option<ChannelId>,
    ) -> Result<u64> {
        let Some(guild) = self.get_guild_inner(guild_id)? else {
            return Ok(0);
        };
        let roles = self.roles_held_inner(guild_id, author, RoleLookup::Head)?;
        let (channel, category) = match channel {
            Some(channel_id) => (
                Some(channel_id),
                self.permission_category_inner(guild_id, channel_id)?,
            ),
            None => (None, None),
        };
        let overrides = self.overrides_for_inner(guild_id, channel, category)?;
        Ok(effective_permissions(
            guild.founder == author,
            &roles,
            &overrides,
            channel,
            category,
        ))
    }

    /// Rules shared by every message kind that can reply, mention or carry
    /// files. `Message`, `MessageV2` and `MessageV3` differ only in which of
    /// those fields they hold, so the checks live here and cannot drift apart:
    /// a peer accepts exactly what a local post could have produced.
    fn validate_message(
        &self,
        body: &EventBody,
        text: &str,
        guild_present: bool,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
    ) -> Result<()> {
        if !guild_present {
            return Err(CoreError::NotFound(format!("commune {}", body.guild_id)).into());
        }
        validate_message_text_inner(text, !attachments.is_empty())?;
        let Some(channel_id) = body.channel_id else {
            return Err(CoreError::InvalidInput("message has no channel id".to_string()).into());
        };
        self.validate_channel(body.guild_id, channel_id)?;
        if mentions.len() > MAX_MENTIONS {
            return Err(CoreError::InvalidInput(format!(
                "message mentions {} members, limit is {MAX_MENTIONS}",
                mentions.len()
            ))
            .into());
        }
        if !attachments.is_empty() {
            validate_attachments(attachments)?;
        }
        // A reply target that is already local must be a message in the same
        // channel. An unknown target is an inert orphan: the referenced message
        // may simply not have synced yet, and the timeline fold resolves the
        // reference only when it can.
        if let Some(target) = reply_to
            && let Some(target_event) = self.get_event_inner(body.guild_id, target)?
        {
            if !target_event.body.kind.is_message() {
                return Err(CoreError::InvalidInput(format!(
                    "reply target {target} is not a message"
                ))
                .into());
            }
            if target_event.body.channel_id != Some(channel_id) {
                return Err(CoreError::InvalidInput(
                    "a reply must target a message in the same channel".to_string(),
                )
                .into());
            }
        }
        Ok(())
    }

    fn has_event_inner(&self, event_id: EventId) -> Result<bool> {
        // A page batch is already appended and validated; a duplicate in the
        // same page must be reported as stored even though its index row waits
        // for the batch commit.
        if self
            .pending_import
            .borrow()
            .as_ref()
            .is_some_and(|batch| batch.by_id.contains_key(&event_id))
        {
            return Ok(true);
        }
        let txn = self.shards.meta().begin_read()?;
        let table = txn.open_table(EVENTS_BY_ID)?;
        Ok(table.get(event_id.as_bytes().as_slice())?.is_some())
    }

    /// A validated event waiting in the open page batch.
    fn pending_event(&self, event_id: EventId) -> Option<SignedEvent> {
        let pending = self.pending_import.borrow();
        let batch = pending.as_ref()?;
        let index = *batch.by_id.get(&event_id)?;
        Some(batch.events[index].1.clone())
    }

    fn events_after_inner(
        &self,
        guild_id: GuildId,
        cursor: SyncCursor,
        limit: usize,
        max_bytes: usize,
    ) -> Result<EventPage> {
        if limit == 0 {
            return Ok(EventPage {
                events: Vec::new(),
                more: true,
            });
        }

        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_GUILD)?;
        let prefix = guild_id.as_bytes().as_slice();

        // Keys are `guild_id || lamport_be || event_id`, so a redb range from
        // the cursor key starts exactly after the events we already sent.
        let start = guild_event_key(
            guild_id,
            cursor.lamport,
            cursor.event_id.unwrap_or(EventId([0u8; 32])),
        );
        let mut locations = Vec::new();
        let mut bytes = 0usize;
        let mut more = false;

        for item in table.range::<&[u8]>(start.as_slice()..)? {
            let (key, value) = item?;
            let key = key.value();
            if !key.starts_with(prefix) {
                break;
            }
            if key.len() != 72 {
                continue;
            }
            let lamport = u64::from_be_bytes(key[32..40].try_into().expect("key length checked"));
            let mut event_id_bytes = [0u8; 32];
            event_id_bytes.copy_from_slice(&key[40..72]);
            let event_id = EventId(event_id_bytes);
            if !cursor.is_before(lamport, event_id) {
                continue;
            }

            let location = EventLocation::from_bytes(value.value())?;

            // Always make progress: an event larger than the whole byte budget
            // is returned by itself when the page is still empty.
            if locations.len() >= limit
                || (!locations.is_empty() && bytes + location.len as usize > max_bytes)
            {
                more = true;
                break;
            }

            bytes += location.len as usize;
            locations.push(location);
        }
        drop(table);
        drop(txn);

        let mut events = Vec::with_capacity(locations.len());
        for location in locations {
            let event = read_event(&self.guild_dir(guild_id), location)?;
            event.verify()?;
            events.push(event);
        }
        Ok(EventPage { events, more })
    }

    fn guild_lamport_inner(&self, guild_id: GuildId) -> Result<u64> {
        Ok(self.read_guild_clock(guild_id)?.last_lamport)
    }

    fn get_member_inner(&self, guild_id: GuildId, author: AuthorId) -> Result<Option<MemberInfo>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(MEMBERS)?;
        let Some(value) = table.get(member_key(guild_id, author).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    fn has_departed_inner(&self, guild_id: GuildId, author: AuthorId) -> Result<bool> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(META_SOURCE)?;
        let Some(value) = table.get(member_meta_key(guild_id, author).as_slice())? else {
            return Ok(false);
        };
        Ok(postcard::from_bytes::<EventSource>(value.value())?.removed)
    }

    /// Whether `author` was on the roster strictly before `position`.
    ///
    /// Membership is a timeline, so this is the last join/leave entry below the
    /// position, not the current roster row: a member who left and rejoined is
    /// correctly reported as absent in the gap, and a rejoiner's first events
    /// are not refused just because the current row happens to be newer. The
    /// event id in the position breaks Lamport ties, so two events at the same
    /// Lamport can have different answers.
    fn author_was_member_at_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        position: SyncCursor,
    ) -> Result<bool> {
        let Some(event_id) = position.event_id else {
            return Ok(false);
        };
        if position.lamport == 0 {
            return Ok(false);
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(MEMBER_HISTORY)?;
        let prefix = author_key(guild_id, author);
        let mut end = prefix.clone();
        end.extend_from_slice(&position.lamport.to_be_bytes());
        end.extend_from_slice(event_id.as_bytes());
        let mut entries = table
            .range::<&[u8]>(prefix.as_slice()..end.as_slice())?
            .rev();
        let Some(item) = entries.next() else {
            return Ok(false);
        };
        let (_, value) = item?;
        Ok(value.value().first() == Some(&0))
    }

    fn roster_adoption_inner(&self, guild_id: GuildId) -> Result<Option<RosterAdoption>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(ROSTER_ADOPTION)?;
        let Some(value) = table.get(guild_id.as_bytes().as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    /// Whether this guild enforces roster admission.
    ///
    /// True once the founder recorded a `RosterAdopted` marker or the log has
    /// applied a proof-backed `MemberJoinedV2`. A guild with neither is a
    /// legacy event log: it keeps working, but it is not authenticated against
    /// a roster and logs that fact the first time an event is imported.
    fn roster_established_inner(&self, guild_id: GuildId) -> Result<bool> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        if txn
            .open_table(ROSTER_ADOPTION)?
            .get(guild_id.as_bytes().as_slice())?
            .is_some()
        {
            return Ok(true);
        }
        let Some(marker) = txn
            .open_table(ROSTER_MARKER)?
            .get(guild_id.as_bytes().as_slice())?
        else {
            return Ok(false);
        };
        Ok(marker.value() != ROSTER_MARKER_LEGACY)
    }

    /// One-time scan that classifies a guild written by an older release.
    ///
    /// A shard written before this table existed has no marker, and recovery
    /// resumes from its cursor without replaying the old join events. Scanning
    /// once and writing `legacy` or the first `MemberJoinedV2` event id keeps
    /// the answer correct without making every later import walk the log.
    fn backfill_roster_marker(&mut self, guild_id: GuildId) -> Result<()> {
        {
            let db = self.guild_db(guild_id)?;
            let txn = db.begin_read()?;
            if txn
                .open_table(ROSTER_MARKER)?
                .get(guild_id.as_bytes().as_slice())?
                .is_some()
            {
                return Ok(());
            }
        }
        let mut found = None;
        let mut cursor = SyncCursor::start();
        loop {
            let page = self.events_after_inner(guild_id, cursor, 500, 8 * 1024 * 1024)?;
            for event in &page.events {
                if matches!(event.body.kind, EventKind::MemberJoinedV2 { .. }) {
                    found = Some(event.id()?);
                    break;
                }
            }
            if found.is_some() || !page.more {
                break;
            }
            let Some(last) = page.events.last() else {
                break;
            };
            cursor = SyncCursor::after(last)?;
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_write()?;
        {
            let mut table = txn.open_table(ROSTER_MARKER)?;
            let value: &[u8] = match found.as_ref() {
                Some(event_id) => event_id.as_bytes(),
                None => ROSTER_MARKER_LEGACY,
            };
            table.insert(guild_id.as_bytes().as_slice(), value)?;
        }
        txn.commit()?;
        Ok(())
    }

    /// Read back the admission a `MemberJoinedV2` recorded for `invite_id`.
    ///
    /// The seen set is a cache over the log, not a table: scanning the guild's
    /// verified events reconstructs it, so a fresh open or a shard rebuild
    /// cannot disagree with the log. This is the shape the single-use rule
    /// needs; it only records what the event says and makes no admission
    /// decision.
    fn admission_for_invite_inner(
        &self,
        guild_id: GuildId,
        invite_id: [u8; ovvc_core::invite::INVITE_ID_BYTES],
    ) -> Result<Option<AdmissionRecord>> {
        let mut cursor = SyncCursor::start();
        loop {
            let page = self.events_after_inner(guild_id, cursor, 500, 8 * 1024 * 1024)?;
            for event in &page.events {
                let EventKind::MemberJoinedV2 { admission, .. } = &event.body.kind else {
                    continue;
                };
                if admission.invite_id() != Some(invite_id) {
                    continue;
                }
                return Ok(Some(AdmissionRecord {
                    guild_id: event.body.guild_id,
                    author: event.body.author,
                    invite_id,
                    single_use: admission.single_use(),
                    invitee: admission.invitee(),
                    event_id: event.id()?,
                    lamport: event.body.lamport,
                    timestamp: event.body.timestamp,
                }));
            }
            let Some(last) = page.events.last() else {
                return Ok(None);
            };
            if !page.more {
                return Ok(None);
            }
            cursor = SyncCursor::after(last)?;
        }
    }

    /// Freeze the current roster as the admitted set with a founder-signed
    /// marker. The store records the marker; it does not enforce admission.
    fn adopt_roster_inner(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        let guild = self
            .get_guild_inner(guild_id)?
            .ok_or_else(|| CoreError::NotFound(format!("commune {guild_id}")))?;
        let author = identity.author_id();
        if guild.founder != author {
            return Err(CoreError::InvalidInput(format!(
                "only the founder of commune {guild_id} may adopt its roster"
            ))
            .into());
        }
        let members: Vec<AuthorId> = self
            .list_members_inner(guild_id)?
            .into_iter()
            .map(|member| member.author)
            .collect();
        if let Some(existing) = self.roster_adoption_inner(guild_id)?
            && existing.members == members
        {
            return Ok(None);
        }
        let payload = postcard::to_allocvec(&members)?;
        let event = self.append_new_event(
            guild_id,
            None,
            EventKind::Unknown {
                tag: ROSTER_ADOPTED_KIND_TAG,
                payload,
            },
            identity,
        )?;
        Ok(Some(event))
    }

    fn author_prev_conflict_inner(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> Result<Option<PrevConflict>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(AUTHOR_CONFLICT)?;
        let Some(value) = table.get(author_key(guild_id, author).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    fn set_display_name_inner(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let display_name = validate_name(display_name, "display name")?.to_string();
        let author = identity.author_id();
        // A local rename decorates a roster row; it does not create one.
        // Membership enters through the event log, not through this call.
        let member = self
            .get_member_inner(guild_id, author)?
            .ok_or_else(|| CoreError::NotFound(format!("member {author} in commune {guild_id}")))?;
        if member.display_name == display_name {
            return Ok(None);
        }

        let event = self.append_new_event(
            guild_id,
            None,
            EventKind::MemberRenamed { display_name },
            identity,
        )?;
        Ok(Some(event))
    }

    fn set_profile_inner(
        &mut self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let author = identity.author_id();
        if self.get_member_inner(guild_id, author)?.is_none() {
            return Err(
                CoreError::NotFound(format!("member {author} in commune {guild_id}")).into(),
            );
        }
        validate_profile(about, pronouns, links)?;
        let kind = match avatar {
            Some(avatar) => EventKind::MemberProfileUpdatedV2 {
                about: about.to_string(),
                pronouns: pronouns.to_string(),
                links: links.to_vec(),
                avatar,
            },
            None => EventKind::MemberProfileUpdated {
                about: about.to_string(),
                pronouns: pronouns.to_string(),
                links: links.to_vec(),
            },
        };
        self.append_new_event(guild_id, None, kind, identity)
    }

    /// Resolve the latest profile and derived activity from the small
    /// per-author indexes.
    ///
    /// The rows are maintained on apply and rebuilt from the log on replay or
    /// on the one-time backfill, so this reads two rows instead of folding the
    /// guild. The old fold is still the definition: the latest
    /// `(lamport, event_id)` profile wins, `last_activity` is the newest event
    /// timestamp, and `message_count` counts the author's messages that the
    /// author has not deleted.
    fn member_profile_inner(&self, guild_id: GuildId, author: AuthorId) -> Result<MemberProfile> {
        let member = self
            .get_member_inner(guild_id, author)?
            .ok_or_else(|| CoreError::NotFound(format!("member {author} in commune {guild_id}")))?;
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let profile = {
            let table = txn.open_table(PROFILES)?;
            match table.get(member_key(guild_id, author).as_slice())? {
                Some(value) => Some(postcard::from_bytes::<ProfileRecord>(value.value())?),
                None => None,
            }
        };
        let activity = {
            let table = txn.open_table(AUTHOR_ACTIVITY)?;
            match table.get(member_key(guild_id, author).as_slice())? {
                Some(value) => postcard::from_bytes::<AuthorActivity>(value.value())?,
                None => AuthorActivity::default(),
            }
        };

        let (about, pronouns, links, avatar, updated_at) = match profile {
            Some(profile) => (
                profile.about,
                profile.pronouns,
                profile.links,
                profile.avatar,
                profile.updated_at,
            ),
            None => (String::new(), String::new(), Vec::new(), None, 0),
        };

        Ok(MemberProfile {
            guild_id,
            author,
            display_name: member.display_name,
            about,
            pronouns,
            links,
            avatar,
            joined_at: member.joined_at,
            updated_at,
            message_count: activity.message_count,
            last_activity: activity.last_activity,
        })
    }

    /// Bounded, newest-first search over the guild's event index.
    ///
    /// The walk reads `EVENTS_BY_GUILD` backwards and stops at `limit` folded
    /// hits. Each message's effective body is read from the `MESSAGE_EDITS`
    /// row for `(message, author)` and its deletion from `MESSAGE_DELETED`, so
    /// the walk makes no assumption about the order modifications arrived in.
    ///
    /// Records are decoded with `read_event`, which checks the framing and the
    /// record checksum but does not re-run Ed25519. The log is verified on
    /// open, import and append, and a tampered disk is caught by that
    /// verification, so a read path must not pay a signature check per event on
    /// every query. This is the same assumption `events_after` makes internally;
    /// it skips the explicit `verify()` only here because search can visit tens
    /// of thousands of records per call.
    ///
    /// `more` is true when the scan bound (or the caller's limit) ended the
    /// walk with older rows still present.
    fn search_inner(&self, guild_id: GuildId, query: &str, limit: usize) -> Result<SearchPage> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(SearchPage {
                hits: Vec::new(),
                more: false,
            });
        }
        let needle = query.to_lowercase();

        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_GUILD)?;
        let edits = txn.open_table(MESSAGE_EDITS)?;
        let deletions = txn.open_table(MESSAGE_DELETED)?;
        let prefix = guild_id.as_bytes();
        let mut end = prefix.to_vec();
        end.extend_from_slice(&[0xff; 40]);
        let mut rows = table
            .range::<&[u8]>(prefix.as_slice()..end.as_slice())?
            .rev();

        let mut hits = Vec::new();
        let mut scanned = 0usize;
        let mut more = false;

        while let Some(item) = rows.next() {
            let (key_guard, value_guard) = item?;
            if !key_guard.value().starts_with(prefix) {
                break;
            }
            if key_guard.value().len() != 72 {
                continue;
            }
            let location = EventLocation::from_bytes(value_guard.value())?;
            drop(value_guard);
            drop(key_guard);
            if scanned >= SEARCH_SCAN_EVENTS {
                more = true;
                break;
            }
            scanned += 1;

            let event = read_event(&self.guild_dir(guild_id), location)?;
            let kind = &event.body.kind;
            if kind.is_message() {
                let event_id = event.id()?;
                let author = event.body.author;
                let key = message_id_author_key(guild_id, event_id, author);
                let deleted = deletions.get(key.as_slice())?.is_some();
                if deleted {
                    if hits.len() == limit {
                        more = rows.next().is_some();
                        break;
                    }
                    continue;
                }
                let body = match edits.get(key.as_slice())? {
                    Some(value) => postcard::from_bytes::<EditRecord>(value.value())?.body,
                    None => kind
                        .message_body()
                        .expect("is_message implies a body")
                        .to_string(),
                };
                if body.to_lowercase().contains(&needle) {
                    hits.push(SearchHit { event, body });
                }
            }

            if hits.len() == limit {
                more = rows.next().is_some();
                break;
            }
        }
        Ok(SearchPage { hits, more })
    }

    /// Every index announcement, grouped the way `list_guilds` orders guilds.
    fn dm_announcements_inner(&self) -> Result<Vec<IndexedDirectAnnouncement>> {
        let mut announcements = Vec::new();
        for guild in self.list_guilds_inner()? {
            let db = self.guild_db(guild.id)?;
            let txn = db.begin_read()?;
            let table = txn.open_table(DM_ANNOUNCEMENTS)?;
            let prefix = guild.id.as_bytes();
            for item in table.iter()? {
                let (key, value) = item?;
                if !key.value().starts_with(prefix) {
                    continue;
                }
                let row = postcard::from_bytes::<DmAnnouncement>(value.value())?;
                announcements.push(IndexedDirectAnnouncement {
                    context: guild.id,
                    dm: row.dm,
                    author: row.author,
                    peer: row.peer,
                    timestamp: row.timestamp,
                });
            }
        }
        Ok(announcements)
    }

    fn announce_direct_message_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        peer: AuthorId,
        dm: GuildId,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        self.validate_channel(guild_id, channel_id)?;
        let author = identity.author_id();
        direct_message_target(author, peer, dm)?;
        if self.get_member_inner(guild_id, peer)?.is_none() {
            return Err(CoreError::NotFound(format!("member {peer} in commune {guild_id}")).into());
        }
        self.append_new_event(
            guild_id,
            Some(channel_id),
            EventKind::DirectMessageOpened { peer, dm },
            identity,
        )
    }

    fn append_friend_event_inner(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        kind: EventKind,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        self.validate_channel(guild_id, channel_id)?;
        let peer = match &kind {
            EventKind::FriendRequested { peer } => *peer,
            EventKind::FriendResponded { peer, .. } => *peer,
            _ => {
                return Err(CoreError::InvalidInput(
                    "friend writes only append FriendRequested or FriendResponded".to_string(),
                )
                .into());
            }
        };
        if peer == identity.author_id() {
            return Err(CoreError::InvalidInput(
                "cannot record a friendship with yourself".to_string(),
            )
            .into());
        }
        self.append_new_event(guild_id, Some(channel_id), kind, identity)
    }

    fn delete_guild_inner(&mut self, guild_id: GuildId, identity: &Identity) -> Result<()> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        // A direct conversation is not a commune lifecycle object. Deleting
        // its guild would leave the announcement in the parent commune and
        // the DM would reappear as an empty placeholder. The DM window owns
        // closing/removing a conversation.
        let members = self.list_members_inner(guild_id)?;
        if members.len() == 2
            && let Some(peer) = members
                .iter()
                .find(|member| member.author != identity.author_id())
            && direct_guild_id(&identity.author_id(), &peer.author) == guild_id
        {
            return Err(CoreError::InvalidInput(
                "a direct conversation cannot be deleted as a commune; remove it from the direct-message list instead"
                    .to_string(),
            )
            .into());
        }
        // Leave first when this identity is still on the roster, so the
        // deletion does not silently strand a membership row in the log.
        let _ = self.leave_guild_inner(guild_id, identity)?;
        // Drop the open append handle before removing its directory. The log's
        // Drop flushes the last batch; doing it after `remove_dir_all` would
        // recreate the path.
        self.logs.borrow_mut().remove(&guild_id);
        let dir = self.guild_dir(guild_id);
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let txn = self.shards.meta().begin_write()?;
        {
            // The event-id directory is global and must lose this guild's
            // rows in the same transaction as the guild row. A dangling id
            // makes a re-created guild treat its re-sent history as
            // duplicates and silently drop it.
            let mut stale = Vec::new();
            {
                let table = txn.open_table(EVENTS_BY_ID)?;
                for item in table.iter()? {
                    let (key, value) = item?;
                    if let Ok(event_ref) = EventRef::from_bytes(value.value())
                        && event_ref.guild_id == guild_id
                    {
                        stale.push(key.value().to_vec());
                    }
                }
            }
            let mut events = txn.open_table(EVENTS_BY_ID)?;
            for key in stale {
                events.remove(key.as_slice())?;
            }
            let mut guilds = txn.open_table(GUILDS)?;
            guilds.remove(guild_id.as_bytes().as_slice())?;
            let mut claims = txn.open_table(META_SOURCE)?;
            claims.remove(guild_meta_key(guild_id).as_slice())?;
        }
        txn.commit()?;
        // The shard is not canonical; if this fails, the log directory is
        // already gone and the next open prunes the orphan shard.
        if let Err(error) = self.shards.remove_guild_shard(guild_id) {
            let _ = error;
        }
        Ok(())
    }

    fn leave_guild_inner(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        if self.get_guild_inner(guild_id)?.is_none() {
            return Err(CoreError::NotFound(format!("commune {guild_id}")).into());
        }
        let author = identity.author_id();
        if self.get_member_inner(guild_id, author)?.is_none() {
            return Ok(None);
        }
        let event = self.append_new_event(guild_id, None, EventKind::MemberLeft, identity)?;
        Ok(Some(event))
    }

    fn list_guilds_inner(&self) -> Result<Vec<GuildMeta>> {
        let txn = self.shards.meta().begin_read()?;
        let table = txn.open_table(GUILDS)?;
        let mut guilds = Vec::new();
        for item in table.iter()? {
            let (_, value) = item?;
            guilds.push(postcard::from_bytes(value.value())?);
        }
        guilds.sort_by(|a: &GuildMeta, b: &GuildMeta| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(guilds)
    }

    fn get_guild_inner(&self, guild_id: GuildId) -> Result<Option<GuildMeta>> {
        let txn = self.shards.meta().begin_read()?;
        let table = txn.open_table(GUILDS)?;
        let Some(value) = table.get(guild_id.as_bytes().as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    fn list_channels_inner(&self, guild_id: GuildId) -> Result<Vec<ChannelMeta>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CHANNELS)?;
        let prefix = guild_id.as_bytes().as_slice();
        let mut channels = Vec::new();
        for item in table.iter()? {
            let (key, value) = item?;
            if !key.value().starts_with(prefix) {
                continue;
            }
            channels.push(postcard::from_bytes(value.value())?);
        }
        channels.sort_by(|a: &ChannelMeta, b: &ChannelMeta| a.name.cmp(&b.name));
        Ok(channels)
    }

    fn get_channel_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<ChannelMeta>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CHANNELS)?;
        let Some(value) = table.get(channel_key(guild_id, channel_id).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    fn get_category_inner(
        &self,
        guild_id: GuildId,
        category_id: ChannelId,
    ) -> Result<Option<CategoryMeta>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CATEGORIES)?;
        let Some(value) = table.get(channel_key(guild_id, category_id).as_slice())? else {
            return Ok(None);
        };
        Ok(Some(postcard::from_bytes(value.value())?))
    }

    fn list_categories_inner(&self, guild_id: GuildId) -> Result<Vec<CategoryMeta>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(CATEGORIES)?;
        let prefix = guild_id.as_bytes().as_slice();
        let mut categories = Vec::new();
        for item in table.iter()? {
            let (key, value) = item?;
            if !key.value().starts_with(prefix) {
                continue;
            }
            categories.push(postcard::from_bytes(value.value())?);
        }
        categories.sort_by(|a: &CategoryMeta, b: &CategoryMeta| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(categories)
    }

    fn list_channel_views_inner(&self, guild_id: GuildId) -> Result<Vec<ChannelView>> {
        let channels = self.list_channels_inner(guild_id)?;
        let categories = self.list_categories_inner(guild_id)?;
        let rank: HashMap<ChannelId, (u64, String)> = categories
            .iter()
            .map(|category| (category.id, (category.created_at, category.name.clone())))
            .collect();

        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let layouts = txn.open_table(CHANNEL_LAYOUT)?;
        let mut views = Vec::with_capacity(channels.len());
        for channel in channels {
            let layout = match layouts.get(channel_key(guild_id, channel.id).as_slice())? {
                Some(value) => postcard::from_bytes::<ChannelLayout>(value.value())?,
                None => ChannelLayout::default(),
            };
            views.push(ChannelView {
                id: channel.id,
                guild_id: channel.guild_id,
                name: channel.name,
                created_by: channel.created_by,
                created_at: channel.created_at,
                kind: layout.kind,
                parent: layout.parent,
            });
        }
        drop(layouts);
        drop(txn);

        // Sidebar order: uncategorised channels first, then each category in
        // creation order with its channels underneath. Names break ties so two
        // peers with the same events list the sidebar identically.
        views.sort_by(|a, b| {
            let key_a = view_sort_key(a, &rank);
            let key_b = view_sort_key(b, &rank);
            key_a.cmp(&key_b)
        });
        Ok(views)
    }

    fn list_threads_inner(
        &self,
        guild_id: GuildId,
        parent_channel: Option<ChannelId>,
        parent_message: Option<EventId>,
    ) -> Result<Vec<ThreadView>> {
        let views = self.list_channel_views_inner(guild_id)?;
        let db = self.guild_db(guild_id)?;
        let parents: Vec<(ChannelId, EventId)> = {
            let txn = db.begin_read()?;
            let table = txn.open_table(THREAD_PARENT)?;
            let mut parents = Vec::new();
            for view in views.iter().filter(|view| view.kind == ChannelKind::Thread) {
                let Some(value) = table.get(channel_key(guild_id, view.id).as_slice())? else {
                    continue;
                };
                parents.push((view.id, EventId::from_slice(value.value())?));
            }
            parents
        };

        let mut threads = Vec::new();
        for view in views
            .into_iter()
            .filter(|view| view.kind == ChannelKind::Thread)
        {
            let Some((_, message_id)) = parents.iter().find(|(id, _)| *id == view.id) else {
                continue;
            };
            let message_id = *message_id;
            if parent_message.is_some_and(|wanted| wanted != message_id) {
                continue;
            }
            // The creation event stores the message, not the channel, so the
            // channel is resolved from the message that actually carries it.
            let Some(parent_channel_id) = self
                .get_event_inner(guild_id, message_id)?
                .and_then(|event| event.body.channel_id)
            else {
                continue;
            };
            if parent_channel.is_some_and(|wanted| wanted != parent_channel_id) {
                continue;
            }
            threads.push(ThreadView {
                channel: view,
                parent_channel: parent_channel_id,
                parent_message: message_id,
            });
        }
        threads.sort_by(|a, b| {
            a.channel
                .created_at
                .cmp(&b.channel.created_at)
                .then_with(|| a.channel.name.cmp(&b.channel.name))
                .then_with(|| a.channel.id.cmp(&b.channel.id))
        });
        Ok(threads)
    }

    fn list_members_inner(&self, guild_id: GuildId) -> Result<Vec<MemberInfo>> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(MEMBERS)?;
        let prefix = guild_id.as_bytes().as_slice();
        let mut members = Vec::new();
        for item in table.iter()? {
            let (key, value) = item?;
            if !key.value().starts_with(prefix) {
                continue;
            }
            members.push(postcard::from_bytes(value.value())?);
        }
        members.sort_by(|a: &MemberInfo, b: &MemberInfo| {
            a.display_name
                .cmp(&b.display_name)
                .then_with(|| a.author.cmp(&b.author))
        });
        Ok(members)
    }

    fn history_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> Result<Vec<SignedEvent>> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_CHANNEL)?;
        let prefix = channel_prefix(guild_id, channel_id);
        // Walk the newest rows first and stop at `limit`. A channel can hold
        // millions of events, and only the last `limit` are wanted, so parsing
        // the whole index under the store mutex buys nothing.
        let mut end = prefix.clone();
        end.extend_from_slice(&[0xff; 41]);
        let mut locations = Vec::with_capacity(limit);
        for item in table
            .range::<&[u8]>(prefix.as_slice()..end.as_slice())?
            .rev()
        {
            let (key, value) = item?;
            if !key.value().starts_with(&prefix) {
                continue;
            }
            locations.push(EventLocation::from_bytes(value.value())?);
            if locations.len() == limit {
                break;
            }
        }
        drop(table);
        drop(txn);

        // The scan ran newest first; callers render a page oldest first.
        locations.reverse();
        let mut events = Vec::with_capacity(locations.len());
        for location in locations {
            let event = read_event(&self.guild_dir(guild_id), location)?;
            event.verify()?;
            events.push(event);
        }
        Ok(events)
    }

    fn history_before_inner(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> Result<EventPage> {
        if limit == 0 {
            return Ok(EventPage {
                events: Vec::new(),
                more: true,
            });
        }

        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_CHANNEL)?;
        let prefix = channel_prefix(guild_id, channel_id);
        // An exclusive upper bound. A cursor names its event exactly; without
        // one, `prefix || 0xff * 41` sorts after every key that starts with
        // this channel prefix and before the next prefix in the table.
        let end = match cursor.and_then(|cursor| cursor.event_id.map(|id| (cursor.lamport, id))) {
            Some((lamport, event_id)) => channel_event_key(guild_id, channel_id, lamport, event_id),
            None => {
                let mut end = prefix.clone();
                end.extend_from_slice(&[0xff; 41]);
                end
            }
        };

        let mut locations = Vec::with_capacity(limit);
        let mut more = false;
        for item in table
            .range::<&[u8]>(prefix.as_slice()..end.as_slice())?
            .rev()
        {
            let (key, value) = item?;
            let key = key.value();
            if !key.starts_with(&prefix) || key.len() != prefix.len() + 8 + 32 {
                continue;
            }
            if locations.len() == limit {
                more = true;
                break;
            }
            locations.push(EventLocation::from_bytes(value.value())?);
        }
        drop(table);
        drop(txn);

        // The scan runs newest first; callers prepend a page, so hand it back
        // oldest first.
        locations.reverse();
        let mut events = Vec::with_capacity(locations.len());
        for location in locations {
            let event = read_event(&self.guild_dir(guild_id), location)?;
            event.verify()?;
            events.push(event);
        }
        Ok(EventPage { events, more })
    }

    fn get_event_inner(&self, guild_id: GuildId, event_id: EventId) -> Result<Option<SignedEvent>> {
        // A target earlier in the same page is validated against the event this
        // store has already accepted, not treated as an orphan because its
        // index row is waiting for the batch commit.
        if let Some(event) = self.pending_event(event_id) {
            return Ok((event.body.guild_id == guild_id).then_some(event));
        }
        let event_ref = {
            let txn = self.shards.meta().begin_read()?;
            let table = txn.open_table(EVENTS_BY_ID)?;
            let Some(value) = table.get(event_id.as_bytes().as_slice())? else {
                return Ok(None);
            };
            EventRef::from_bytes(value.value())?
        };
        // The id directory is global while locations are guild-local. A
        // location that happens to exist in the requested guild (every guild's
        // first record starts at the same offset) must not turn into an
        // id-confusion bug that returns somebody else's event.
        if event_ref.guild_id != guild_id {
            return Ok(None);
        }
        let event = read_event(&self.guild_dir(guild_id), event_ref.location)?;
        if event.verify()? != event_id || event.body.guild_id != guild_id {
            return Ok(None);
        }
        Ok(Some(event))
    }

    fn put_blob_inner(&mut self, id: AttachmentId, bytes: &[u8]) -> Result<()> {
        if bytes.len() as u64 > MAX_ATTACHMENT_BYTES {
            return Err(CoreError::InvalidInput(format!(
                "attachment is {} bytes, over the {MAX_ATTACHMENT_BYTES} byte limit",
                bytes.len()
            ))
            .into());
        }
        let actual = hash_bytes(bytes);
        if actual != id {
            return Err(CoreError::InvalidInput(format!(
                "attachment bytes hash to {}, not {}",
                actual.short(),
                id.short()
            ))
            .into());
        }
        let db = self.shards.blob_db(id)?;
        let txn = db.begin_write()?;
        {
            let mut table = txn.open_table(BLOBS)?;
            table.insert(id.as_bytes().as_slice(), bytes)?;
        }
        txn.commit()?;
        Ok(())
    }

    fn get_blob_inner(&self, id: AttachmentId) -> Result<Option<Vec<u8>>> {
        let db = self.shards.blob_db(id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(BLOBS)?;
        let Some(value) = table.get(id.as_bytes().as_slice())? else {
            return Ok(None);
        };
        Ok(Some(value.value().to_vec()))
    }
}

impl Store {
    fn append_new_event(
        &mut self,
        guild_id: GuildId,
        channel_id: Option<ChannelId>,
        kind: EventKind,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let timestamp = now_unix();
        self.append_new_event_at(guild_id, channel_id, kind, timestamp, identity)
    }

    /// `append_new_event` with an explicit timestamp.
    ///
    /// A moderation write validates `until` against the event's own timestamp,
    /// so the two must be the same value; generating a second `now_unix()` in
    /// between could make a local event fail the structural rule its peer
    /// applies on import.
    fn append_new_event_at(
        &mut self,
        guild_id: GuildId,
        channel_id: Option<ChannelId>,
        kind: EventKind,
        timestamp: u64,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let author = identity.author_id();
        let state = self.read_author_state(guild_id, author)?;
        let clock = self.read_guild_clock(guild_id)?;
        let seq = state.next_seq;
        let lamport = state
            .last_lamport
            .max(clock.last_lamport)
            .checked_add(1)
            .ok_or_else(|| {
                CoreError::InvalidInput("commune lamport clock is exhausted".to_string())
            })?;

        let body = EventBody {
            version: EVENT_VERSION,
            guild_id,
            channel_id,
            author,
            seq,
            lamport,
            timestamp,
            prev: state.prev,
            kind,
        };
        // The local write gate (§5.1): the same authorization bar an imported
        // event meets, evaluated at the head. Before this call existed,
        // `append_new_event` signed whatever a local caller asked for and the
        // import gate alone would have refused it (F7).
        self.authorize_local_inner(&body)?;
        let event = identity.sign_body(body)?;
        self.append_signed_event(event.clone())?;
        Ok(event)
    }

    /// Append an already signed event to its guild log and index it.
    ///
    /// Returns `false` when the event id is already stored. That check is what
    /// stops a retried append from writing the same record twice; the log and
    /// index are addressed by event id, not by call order.
    fn append_signed_event(&mut self, event: SignedEvent) -> Result<bool> {
        let event_id = event.id()?;
        // A local or structural append must not be ordered behind an open page
        // batch: it reads the author head and the guild clock, which the batch
        // has advanced but not committed.
        self.flush_import_batch()?;
        if self.has_event_inner(event_id)? {
            return Ok(false);
        }

        let guild_id = event.body.guild_id;
        let payload = event.to_bytes()?;
        let (location, position) = self.with_log(guild_id, |log| {
            let location = log.append(&payload)?;
            Ok((location, log.position()))
        })?;
        #[cfg(test)]
        self.syncs.fetch_add(1, Ordering::SeqCst);

        self.commit_event_indexes(event_id, location, &position, &event)?;
        Ok(true)
    }

    /// Commit the location and the index rows as one step.
    ///
    /// The payload is already durable in the segment log by the time this
    /// runs. If the index transaction fails, the record would otherwise stay
    /// invisible until the next open, and a retry could append it again and
    /// sign a second event at the same `(seq, lamport, prev)`. Recover only
    /// the affected guild straight away: that reopens and repairs its log (so
    /// a cached append handle cannot keep writing past a truncated tail) and
    /// re-indexes from its durable cursor, which is the single event that
    /// failed rather than a whole-store rebuild.
    fn commit_event_indexes(
        &mut self,
        event_id: EventId,
        location: EventLocation,
        position: &ScanPosition,
        event: &SignedEvent,
    ) -> Result<()> {
        match self.try_commit_event_indexes(event_id, location, position, event) {
            Ok(()) => Ok(()),
            Err(error) => {
                let guild_id = event.body.guild_id;
                let path = self.guild_dir(guild_id);
                self.recover_guild(guild_id, &path, false)?;
                if self.has_event_inner(event_id)? {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    fn try_commit_event_indexes(
        &self,
        event_id: EventId,
        location: EventLocation,
        position: &ScanPosition,
        event: &SignedEvent,
    ) -> Result<()> {
        let guild_id = event.body.guild_id;
        let guild_db = self.guild_db(guild_id)?;
        let guild_txn = guild_db.begin_write()?;
        insert_guild_event_indexes(&guild_txn, event_id, location, event, true)?;
        let meta_txn = self.shards.meta().begin_write()?;
        insert_meta_event_indexes(&meta_txn, event_id, guild_id, location, event)?;
        // The cursor travels in the same meta transaction as the directory
        // row, so it can never name a record whose index row is not durable.
        write_recovery_cursor_in(&meta_txn, guild_id, position)?;

        #[cfg(test)]
        if self.fail_index_commit.swap(false, Ordering::SeqCst) {
            // Leave both transactions uncommitted, exactly as a failed commit
            // does, then report the failure.
            return Err(CoreError::Backend("injected index commit failure".to_string()).into());
        }

        // The guild shard commits first: the payload is already durable in
        // that guild's log, so recovery can rebuild the meta directory from it.
        guild_txn.commit()?;
        meta_txn.commit()?;
        #[cfg(test)]
        self.import_commits.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn read_author_state(&self, guild_id: GuildId, author: AuthorId) -> Result<AuthorState> {
        // An open page batch advances its authors' heads before the commit.
        // `link_author_history` and the budget check must see that projection,
        // otherwise the second event from an author in one page would be
        // refused as a fork.
        if let Some(state) = self
            .pending_import
            .borrow()
            .as_ref()
            .filter(|batch| batch.guild_id == guild_id)
            .and_then(|batch| batch.authors.get(&author))
        {
            return Ok(*state);
        }
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(AUTHOR_STATE)?;
        let Some(value) = table.get(author_key(guild_id, author).as_slice())? else {
            return Ok(AuthorState::default());
        };
        Ok(postcard::from_bytes(value.value())?)
    }

    fn read_guild_clock(&self, guild_id: GuildId) -> Result<GuildClock> {
        let committed = {
            let db = self.guild_db(guild_id)?;
            let txn = db.begin_read()?;
            let table = txn.open_table(GUILD_CLOCK)?;
            match table.get(guild_id.as_bytes().as_slice())? {
                Some(value) => postcard::from_bytes(value.value())?,
                None => GuildClock::default(),
            }
        };
        // An open page batch has not written GUILD_CLOCK yet, but these are the
        // newest events this store has seen: a local write or the next import
        // must not order itself behind them.
        let pending = self
            .pending_import
            .borrow()
            .as_ref()
            .filter(|batch| batch.guild_id == guild_id)
            .map_or(0, |batch| batch.last_lamport);
        Ok(GuildClock {
            last_lamport: committed.last_lamport.max(pending),
        })
    }

    fn guild_dir(&self, guild_id: GuildId) -> PathBuf {
        guild_dir(&self.root, guild_id)
    }

    /// Run `action` against the open append log for `guild_id`.
    ///
    /// Opening is lazy and the log is kept for the process lifetime. It lives
    /// behind a `RefCell` so a read-only method can settle a pending import
    /// batch (which needs `&mut AppendLog` for the fsync) without taking
    /// `&mut self`.
    fn with_log<R>(
        &self,
        guild_id: GuildId,
        action: impl FnOnce(&mut AppendLog) -> Result<R>,
    ) -> Result<R> {
        let mut logs = self.logs.borrow_mut();
        let log = match logs.entry(guild_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let dir = self.guild_dir(guild_id);
                create_dir_private(&dir)?;
                entry.insert(AppendLog::open(&dir)?)
            }
        };
        action(log)
    }

    fn recover(&mut self) -> Result<()> {
        let guilds_dir = self.root.join("guilds");
        create_dir_private(&guilds_dir)?;

        let mut guilds: Vec<(GuildId, PathBuf)> = Vec::new();
        for entry in fs::read_dir(&guilds_dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                return Err(CoreError::CorruptLog {
                    path,
                    reason: "guild directory must not be a symlink".to_string(),
                }
                .into());
            }
            if !file_type.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(guild_id) = name.parse::<GuildId>() else {
                continue;
            };
            // Every read builds the path from `guild_id.to_hex()`. A directory
            // spelled differently (uppercase, whitespace-padded) would be
            // recovered but never read, and a later post would fork the guild
            // into a second directory.
            if name != guild_id.to_hex() {
                return Err(CoreError::CorruptLog {
                    path,
                    reason: format!(
                        "guild directory name {name:?} is not canonical; expected {:?}",
                        guild_id.to_hex()
                    ),
                }
                .into());
            }
            guilds.push((guild_id, path));
        }

        // Drop index shards whose event log directory disappeared entirely.
        // The logs are canonical, so a shard without a log is an orphan.
        let visited_guilds: HashSet<[u8; 32]> = guilds
            .iter()
            .map(|(guild_id, _)| *guild_id.as_bytes())
            .collect();
        for (guild_id, _) in self.shards.guild_shard_files()? {
            if !visited_guilds.contains(guild_id.as_bytes()) {
                self.shards.remove_guild_shard(guild_id)?;
            }
        }

        // One streaming pass per guild indexes whatever its log holds past the
        // recovery cursor. A guild with no cursor, or whose sealed prefix
        // changed (a lost shard, a truncated segment, the first open after an
        // upgrade), is replayed from the start; a matching cursor resumes where
        // the last open stopped. Every record is decoded, indexed and dropped
        // before the next one is read, and only the cursor travels between
        // opens, so opening a large store no longer buffers its history.
        // Snapshot the guilds whose index shard is missing *before* this pass
        // opens anything: `guild_db` creates the file, so a later check would
        // always find it present and skip the rebuild.
        let fresh_shards: HashSet<[u8; 32]> = guilds
            .iter()
            .filter(|(guild_id, _)| !self.shards.guild_shard_exists(*guild_id))
            .map(|(guild_id, _)| *guild_id.as_bytes())
            .collect();

        let mut rescanned: HashSet<[u8; 32]> = HashSet::new();
        for (guild_id, path) in &guilds {
            let fresh = fresh_shards.contains(guild_id.as_bytes());
            if self.recover_guild(*guild_id, path, fresh)? {
                rescanned.insert(*guild_id.as_bytes());
            }
        }

        // Drop index rows that no longer point at a log record. A resumed
        // guild had its earlier rows validated when the cursor was written, so
        // only a replayed guild is checked row by row; each check reads one
        // record header, never the whole log.
        for (guild_id, _) in &guilds {
            if rescanned.contains(guild_id.as_bytes()) {
                self.prune_guild_indexes(*guild_id)?;
            }
        }

        // Fill the derived per-author/profile/DM rows for a shard written
        // before they existed. A guild whose log was replayed above already
        // carries its marker, so this only pays one scan per upgraded shard.
        for (guild_id, path) in &guilds {
            self.backfill_derived_indexes(*guild_id, path)?;
        }

        // Classify pre-existing guilds only after stale index rows are gone:
        // the scan reads through `events_after`, and a location pointing at a
        // repaired-away tail would fail with UnexpectedEof.
        for (guild_id, _) in &guilds {
            self.backfill_roster_marker(*guild_id)?;
        }

        // The global id directory is checked in one streaming pass: a row is
        // dropped when its guild vanished, or when it belongs to a replayed
        // guild and its log record is gone. Validation resolves reply, edit and
        // reaction targets through this directory, and a dangling row would
        // turn a harmless stale reference into a read failure.
        {
            let txn = self.shards.meta().begin_write()?;
            prune_unvisited_guilds(&txn, &visited_guilds)?;
            self.prune_event_directory(&txn, &visited_guilds, &rescanned)?;
            txn.commit()?;
        }
        Ok(())
    }

    /// Bring one guild's index up to date with its log.
    ///
    /// Returns whether the whole log was replayed (as opposed to resumed from
    /// the durable cursor). This is the unit the write path re-runs after a
    /// failed index commit: it reopens (and repairs) that guild's log, then
    /// indexes only what the cursor is missing, instead of rebuilding every
    /// guild from a write path.
    fn recover_guild(&self, guild_id: GuildId, path: &Path, fresh: bool) -> Result<bool> {
        #[cfg(test)]
        self.recoveries.fetch_add(1, Ordering::SeqCst);
        let db = self.guild_db(guild_id)?;
        let resume = if fresh {
            // A lost shard has no rows, whatever the cursor says.
            None
        } else {
            match read_recovery_cursor(self.shards.meta(), guild_id)? {
                Some(position)
                    if scan_resume_matches(path, &position)?
                        && (!cursor_covers_records(&position)
                            || self.guild_has_events(guild_id)?) =>
                {
                    Some((position.segment, position.next_offset))
                }
                _ => None,
            }
        };
        // Repair a crash-torn tail now, not on the first append. A store
        // opened only for reading would otherwise keep a partial record
        // forever, and every recovery pass would have to skip it. Tail repair
        // starts at the cursor, so a clean reopen reads the tail, not the whole
        // segment, and the opened log is kept for the first append so it does
        // not re-scan either.
        let log = AppendLog::open_from(path, resume)?;
        let truncated = log.truncated();
        self.logs.borrow_mut().insert(guild_id, log);
        let incremental = resume.is_some();

        let db = Arc::clone(&db);
        // Index in batches. A batch is validated event by event first, so the
        // rules still see everything the previous batch committed; when a rule
        // needs a row the open batch has not committed yet (a channel created a
        // few records earlier, a guild row), the batch is flushed and the event
        // is validated again. That keeps one fsynced commit pair per batch
        // instead of two per event, so a large upgrade does not look hung.
        let mut pending: Vec<(EventLocation, SignedEvent)> = Vec::new();
        let position = scan_guild_from(path, false, resume, |location, event| {
            let event_id = event.id()?;
            if event.body.guild_id != guild_id {
                return Err(CoreError::CorruptLog {
                    path: path.to_path_buf(),
                    reason: format!(
                        "event {event_id} belongs to guild {} but was found under {guild_id}",
                        event.body.guild_id
                    ),
                }
                .into());
            }
            // An incremental scan only sees records past the cursor, so they
            // are new by construction; the check still keeps a crash-repeated
            // scan idempotent.
            if incremental && self.guild_event_indexed(guild_id, event.body.lamport, event_id)? {
                return Ok(());
            }
            // The domain import rules can tighten between releases. A record
            // that is already on disk must not make the store impossible to
            // open, so one that current rules reject is logged and skipped
            // rather than indexed.
            let mut attempt = 0;
            let valid = loop {
                match self.validate_import_mode(&event, false) {
                    Ok(()) => break true,
                    Err(error) => {
                        if attempt == 0 && !pending.is_empty() {
                            flush_recovery_batch(&db, self.shards.meta(), guild_id, &mut pending)?;
                            attempt += 1;
                            continue;
                        }
                        eprintln!(
                            "ovvc-store: skipping event {event_id} in commune {guild_id}: {error}"
                        );
                        break false;
                    }
                }
            };
            if !valid {
                return Ok(());
            }
            event.verify()?;
            #[cfg(test)]
            self.recovery_indexed.fetch_add(1, Ordering::SeqCst);
            pending.push((location, event));
            if pending.len() >= RECOVERY_BATCH_EVENTS {
                flush_recovery_batch(&db, self.shards.meta(), guild_id, &mut pending)?;
            }
            Ok(())
        })?;
        flush_recovery_batch(&db, self.shards.meta(), guild_id, &mut pending)?;
        write_recovery_cursor(self.shards.meta(), guild_id, &position)?;
        // A whole-log replay built the derived rows from every event, so the
        // one-time backfill has nothing to do for this guild.
        if !incremental {
            write_derived_marker(&db, guild_id)?;
        }
        // A repaired tail means an index row may point at the record that was
        // just cut. Report the guild as rescanned so the caller prunes it; a
        // clean resume is the only case that does not need the pass.
        Ok(!incremental || truncated)
    }

    /// Fill the derived profile/activity/message/DM rows for a guild whose log
    /// was indexed before those tables existed.
    ///
    /// The scan is one pass over the log, without signature checks: recovery
    /// already verified every record on the open that indexed it, and the
    /// shard's marker is only written after the whole pass succeeds. A crash
    /// mid-pass leaves the marker absent, so the next open clears the partial
    /// rows and starts over instead of double counting messages.
    fn backfill_derived_indexes(&self, guild_id: GuildId, path: &Path) -> Result<()> {
        {
            let db = self.guild_db(guild_id)?;
            let txn = db.begin_read()?;
            if txn
                .open_table(DERIVED_INDEX)?
                .get(guild_id.as_bytes().as_slice())?
                .is_some()
            {
                return Ok(());
            }
        }

        #[cfg(test)]
        self.derived_backfills.fetch_add(1, Ordering::SeqCst);
        let db = self.guild_db(guild_id)?;
        {
            let txn = db.begin_write()?;
            let prefix = guild_id.as_bytes();
            for definition in [
                PROFILES,
                AUTHOR_ACTIVITY,
                MESSAGE_AUTHOR,
                MESSAGE_EDITS,
                MESSAGE_DELETED,
                DM_ANNOUNCEMENTS,
            ] {
                let mut table = txn.open_table(definition)?;
                table.retain(|key, _| !key.starts_with(prefix))?;
            }
            txn.commit()?;
        }

        let mut txn = Some(db.begin_write()?);
        let mut indexed = 0usize;
        scan_guild_from(path, false, None, |_, event| {
            update_derived_indexes(
                txn.as_ref().expect("transaction open"),
                &event.body,
                event.id()?,
            )?;
            indexed += 1;
            if indexed >= RECOVERY_BATCH_EVENTS {
                let finished = txn.take().expect("transaction open");
                finished.commit()?;
                txn = Some(db.begin_write()?);
                indexed = 0;
            }
            Ok(())
        })?;
        let finished = txn.take().expect("transaction open");
        {
            let mut table = finished.open_table(DERIVED_INDEX)?;
            table.insert(guild_id.as_bytes().as_slice(), DERIVED_INDEX_VERSION)?;
        }
        finished.commit()?;
        Ok(())
    }

    /// Whether a guild's shard already has the event-index row for one event.
    ///
    /// This is a guild-shard question, not a meta-directory one: a lost guild
    /// shard must be rebuilt even when `index.redb` still claims the events are
    /// indexed.
    fn guild_event_indexed(
        &self,
        guild_id: GuildId,
        lamport: u64,
        event_id: EventId,
    ) -> Result<bool> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_GUILD)?;
        Ok(table
            .get(guild_event_key(guild_id, lamport, event_id).as_slice())?
            .is_some())
    }

    /// Whether this guild's shard holds any event row at all.
    ///
    /// A cursor that covers records plus an empty guild shard means the shard
    /// file was lost, so recovery must replay the log rather than resume.
    fn guild_has_events(&self, guild_id: GuildId) -> Result<bool> {
        let db = self.guild_db(guild_id)?;
        let txn = db.begin_read()?;
        let table = txn.open_table(EVENTS_BY_GUILD)?;
        let prefix = guild_id.as_bytes();
        let mut range = table.range::<&[u8]>(prefix.as_slice()..)?;
        match range.next() {
            Some(Ok((key, _))) => Ok(key.value().starts_with(prefix)),
            Some(Err(error)) => Err(error.into()),
            None => Ok(false),
        }
    }

    /// Drop this guild's event rows whose log record is gone.
    fn prune_guild_indexes(&self, guild_id: GuildId) -> Result<()> {
        let db = self.guild_db(guild_id)?;
        let dir = self.guild_dir(guild_id);
        let prefix = guild_id.as_bytes();
        let txn = db.begin_write()?;
        prune_missing_locations(&txn, EVENTS_BY_GUILD, prefix, &dir)?;
        prune_missing_locations(&txn, EVENTS_BY_CHANNEL, prefix, &dir)?;
        txn.commit()?;
        Ok(())
    }

    /// Drop `EVENTS_BY_ID` rows that no longer name a log record.
    fn prune_event_directory(
        &self,
        txn: &WriteTransaction,
        visited: &HashSet<[u8; 32]>,
        rescanned: &HashSet<[u8; 32]>,
    ) -> Result<()> {
        let stale: Vec<Vec<u8>> = {
            let table = txn.open_table(EVENTS_BY_ID)?;
            let mut stale = Vec::new();
            for item in table.iter()? {
                let (key, value) = item?;
                let key = key.value();
                let valid = match EventRef::from_bytes(value.value()) {
                    Ok(event_ref) => {
                        let guild = *event_ref.guild_id.as_bytes();
                        visited.contains(&guild)
                            && (!rescanned.contains(&guild)
                                || record_exists(
                                    &self.guild_dir(event_ref.guild_id),
                                    event_ref.location,
                                )?)
                    }
                    Err(_) => false,
                };
                if !valid {
                    stale.push(key.to_vec());
                }
            }
            stale
        };
        if stale.is_empty() {
            return Ok(());
        }
        let mut table = txn.open_table(EVENTS_BY_ID)?;
        for key in stale {
            table.remove(key.as_slice())?;
        }
        Ok(())
    }
}

/// Index one batch of replayed events: the guild shard first, then the meta
/// directory, mirroring the append order so a crash cannot advertise a row
/// whose payload the guild shard does not have.
fn flush_recovery_batch(
    db: &Database,
    meta: &Database,
    guild_id: GuildId,
    pending: &mut Vec<(EventLocation, SignedEvent)>,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let guild_txn = db.begin_write()?;
    for (location, event) in pending.iter() {
        let event_id = event.id()?;
        insert_guild_event_indexes(&guild_txn, event_id, *location, event, false)?;
    }
    guild_txn.commit()?;
    let meta_txn = meta.begin_write()?;
    for (location, event) in pending.iter() {
        let event_id = event.id()?;
        insert_meta_event_indexes(&meta_txn, event_id, guild_id, *location, event)?;
    }
    meta_txn.commit()?;
    pending.clear();
    Ok(())
}

/// Whether a stored cursor already covers at least one record.
fn cursor_covers_records(position: &ScanPosition) -> bool {
    !position.sealed.is_empty() || position.next_offset > SEGMENT_HEADER_LEN
}

/// Read how far recovery has already validated a guild's log.
fn read_recovery_cursor(db: &Database, guild_id: GuildId) -> Result<Option<ScanPosition>> {
    let txn = db.begin_read()?;
    let table = txn.open_table(RECOVERY_STATE)?;
    match table.get(guild_id.as_bytes().as_slice())? {
        Some(value) => Ok(Some(postcard::from_bytes(value.value())?)),
        None => Ok(None),
    }
}

/// Persist a guild's recovery cursor once its log has been indexed.
fn write_recovery_cursor(db: &Database, guild_id: GuildId, position: &ScanPosition) -> Result<()> {
    let txn = db.begin_write()?;
    write_recovery_cursor_in(&txn, guild_id, position)?;
    txn.commit()?;
    Ok(())
}

/// Value stored in `DERIVED_INDEX` once a guild's derived rows are complete.
const DERIVED_INDEX_VERSION: &[u8] = b"derived-v1";

/// Record that `guild_id`'s derived rows were rebuilt from its whole log.
fn write_derived_marker(db: &Database, guild_id: GuildId) -> Result<()> {
    let txn = db.begin_write()?;
    {
        let mut table = txn.open_table(DERIVED_INDEX)?;
        table.insert(guild_id.as_bytes().as_slice(), DERIVED_INDEX_VERSION)?;
    }
    txn.commit()?;
    Ok(())
}

/// Write the cursor into an existing meta transaction.
///
/// The import path puts this row in the same transaction as the event
/// directory rows, so a committed batch and its cursor advance are one durable
/// step and a failed batch cannot leave the cursor ahead of the index.
fn write_recovery_cursor_in(
    txn: &WriteTransaction,
    guild_id: GuildId,
    position: &ScanPosition,
) -> Result<()> {
    let mut table = txn.open_table(RECOVERY_STATE)?;
    let value = postcard::to_allocvec(position)?;
    table.insert(guild_id.as_bytes().as_slice(), value.as_slice())?;
    Ok(())
}

/// Remove guild-scoped index rows that do not point at a log record.
///
/// `EVENTS_BY_GUILD` and `EVENTS_BY_CHANNEL` keys start with the guild id, so
/// only the matching prefix is visited. Each row is checked against its own
/// guild's segment directory: an `EventLocation` is unique only within one
/// guild, and the check reads one record header rather than a whole log.
fn prune_missing_locations(
    txn: &WriteTransaction,
    table: TableDefinition<&[u8], &[u8]>,
    prefix: &[u8],
    guild_dir: &Path,
) -> Result<()> {
    let stale: Vec<Vec<u8>> = {
        let table = txn.open_table(table)?;
        let mut stale = Vec::new();
        for item in table.range::<&[u8]>(prefix..)? {
            let (key, value) = item?;
            let key = key.value();
            // Keys are sorted, so once the prefix no longer matches there is
            // nothing left for this guild.
            if !key.starts_with(prefix) {
                break;
            }
            match EventLocation::from_bytes(value.value()) {
                Ok(location) if record_exists(guild_dir, location)? => {}
                _ => stale.push(key.to_vec()),
            }
        }
        stale
    };
    if !stale.is_empty() {
        let mut table = txn.open_table(table)?;
        for key in stale {
            table.remove(key.as_slice())?;
        }
    }
    Ok(())
}

/// Remove `GUILDS` rows whose guild directory was not recovered at all.
///
/// The guild event logs are canonical, so a directory that vanished takes its
/// index shard with it; the meta directory must not keep advertising it. The
/// guild's metadata claim is removed in the same transaction: guild ids are
/// reused by direct messages, so a stale claim would make a re-created DM look
/// already claimed and permanently un-creatable.
fn prune_unvisited_guilds(txn: &WriteTransaction, visited: &HashSet<[u8; 32]>) -> Result<()> {
    let stale: Vec<Vec<u8>> = {
        let table = txn.open_table(GUILDS)?;
        let mut stale = Vec::new();
        for item in table.iter()? {
            let (key, _) = item?;
            let key = key.value();
            let valid = key.len() == 32 && {
                let mut guild = [0u8; 32];
                guild.copy_from_slice(key);
                visited.contains(&guild)
            };
            if !valid {
                stale.push(key.to_vec());
            }
        }
        stale
    };
    if !stale.is_empty() {
        let mut guilds = txn.open_table(GUILDS)?;
        let mut claims = txn.open_table(META_SOURCE)?;
        for key in stale {
            guilds.remove(key.as_slice())?;
            if let Ok(guild_id) = GuildId::from_slice(&key) {
                claims.remove(guild_meta_key(guild_id).as_slice())?;
            }
        }
    }
    Ok(())
}

/// The `(lamport, event_id)` that last wrote a metadata row.
///
/// Metadata must be a pure function of the event set, not of arrival order.
/// Every guild/channel/member row records which event produced it and only a
/// strictly greater tuple may replace it, so any two peers that have seen the
/// same events agree on names even if they applied them in a different order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct EventSource {
    lamport: u64,
    event_id: EventId,
    /// Set when the winning event removed the member. Kept so a later,
    /// unrelated event from before the leave cannot recreate the row.
    removed: bool,
}

impl EventSource {
    fn is_newer_than(self, other: Self) -> bool {
        (self.lamport, self.event_id.as_bytes()) > (other.lamport, other.event_id.as_bytes())
    }
}

fn guild_meta_key(guild_id: GuildId) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b'g');
    key.extend_from_slice(guild_id.as_bytes());
    key
}

fn channel_meta_key(guild_id: GuildId, channel_id: ChannelId) -> Vec<u8> {
    let mut key = Vec::with_capacity(49);
    key.push(b'c');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(channel_id.as_bytes());
    key
}

fn member_meta_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(65);
    key.push(b'm');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

fn roster_adoption_meta_key(guild_id: GuildId) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b'a');
    key.extend_from_slice(guild_id.as_bytes());
    key
}

/// Membership events one guild may record in a marker. Bounded so a malformed
/// or hostile payload cannot turn an import into a large allocation.
const MAX_ROSTER_ADOPTION_MEMBERS: usize = 4096;

/// Decode a `RosterAdopted` marker body, or `None` when it is not one.
///
/// The payload is the postcard encoding of the admitted `AuthorId` list. Only
/// the founder's marker is applied; `validate_import` refuses one signed by
/// anybody else, so this is a shape check, not an authorization check.
fn roster_adoption_from(
    body: &EventBody,
    event_id: EventId,
    payload: &[u8],
) -> Result<Option<RosterAdoption>> {
    if payload.len() > MAX_ROSTER_ADOPTION_MEMBERS * 32 + 8 {
        return Ok(None);
    }
    let Ok(members) = postcard::from_bytes::<Vec<AuthorId>>(payload) else {
        return Ok(None);
    };
    if members.len() > MAX_ROSTER_ADOPTION_MEMBERS {
        return Ok(None);
    }
    Ok(Some(RosterAdoption {
        guild_id: body.guild_id,
        founder: body.author,
        members,
        lamport: body.lamport,
        event_id,
    }))
}

/// The position of every roster change in a guild's `(lamport, event_id)`
/// order.
fn member_history_key(
    guild_id: GuildId,
    author: AuthorId,
    lamport: u64,
    event_id: EventId,
) -> Vec<u8> {
    let mut key = author_key(guild_id, author);
    key.extend_from_slice(&lamport.to_be_bytes());
    key.extend_from_slice(event_id.as_bytes());
    key
}

fn write_member_history(
    txn: &WriteTransaction,
    guild_id: GuildId,
    author: AuthorId,
    lamport: u64,
    event_id: EventId,
    joined: bool,
) -> Result<()> {
    let key = member_history_key(guild_id, author, lamport, event_id);
    let mut table = txn.open_table(MEMBER_HISTORY)?;
    table.insert(key.as_slice(), [u8::from(!joined)].as_slice())?;
    Ok(())
}

/// Record that this guild applies proof-backed admission.
///
/// The value is the establishing event id. The writer runs inside the same
/// shard transaction as the join, so the marker and the roster entry change
/// atomically.
fn write_roster_marker(txn: &WriteTransaction, guild_id: GuildId, event_id: EventId) -> Result<()> {
    let mut table = txn.open_table(ROSTER_MARKER)?;
    table.insert(
        guild_id.as_bytes().as_slice(),
        event_id.as_bytes().as_slice(),
    )?;
    Ok(())
}

/// The key of one role definition row.
fn role_key(guild_id: GuildId, role_id: RoleId) -> Vec<u8> {
    let mut key = Vec::with_capacity(48);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key
}

/// The metadata-claim key of one role definition (`r` prefix, §3.3).
fn role_meta_key(guild_id: GuildId, role_id: RoleId) -> Vec<u8> {
    let mut key = Vec::with_capacity(49);
    key.push(b'r');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key
}

/// The key of one role assignment row.
fn role_assign_key(guild_id: GuildId, author: AuthorId, role_id: RoleId) -> Vec<u8> {
    let mut key = Vec::with_capacity(80);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key
}

/// The metadata-claim key of one role assignment (`a` prefix, §3.3).
fn role_assign_meta_key(guild_id: GuildId, author: AuthorId, role_id: RoleId) -> Vec<u8> {
    let mut key = Vec::with_capacity(81);
    key.push(b'a');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key
}

/// The key of one channel/category override row.
fn role_override_key(guild_id: GuildId, target: ChannelId, role_id: RoleId) -> Vec<u8> {
    let mut key = Vec::with_capacity(64);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(target.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key
}

/// The metadata-claim key of one override (`o` prefix, §3.3).
fn role_override_meta_key(guild_id: GuildId, target: ChannelId, role_id: RoleId) -> Vec<u8> {
    let mut key = Vec::with_capacity(65);
    key.push(b'o');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(target.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key
}

/// The prefix shared by every history entry for one `(role, target)` pair.
fn role_history_prefix(guild_id: GuildId, role_id: RoleId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(80);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(role_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

/// The position of one role grant/revoke in a guild's `(lamport, event_id)`
/// order. Mirrors `member_history_key`; the subject is the assignment target.
fn role_history_key(
    guild_id: GuildId,
    role_id: RoleId,
    author: AuthorId,
    lamport: u64,
    event_id: EventId,
) -> Vec<u8> {
    let mut key = role_history_prefix(guild_id, role_id, author);
    key.extend_from_slice(&lamport.to_be_bytes());
    key.extend_from_slice(event_id.as_bytes());
    key
}

fn write_role_history(
    txn: &WriteTransaction,
    guild_id: GuildId,
    role_id: RoleId,
    author: AuthorId,
    lamport: u64,
    event_id: EventId,
    granted: bool,
) -> Result<()> {
    let key = role_history_key(guild_id, role_id, author, lamport, event_id);
    let mut table = txn.open_table(ROLE_HISTORY)?;
    table.insert(key.as_slice(), [u8::from(granted)].as_slice())?;
    Ok(())
}

/// The key of one custom-emoji row: guild id followed by the name bytes.
///
/// Names are variable length, but the guild id is a fixed 32-byte prefix, so a
/// prefix range over the guild lists exactly its own emoji and no other guild's.
fn emoji_key(guild_id: GuildId, name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(32 + name.len());
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(name.as_bytes());
    key
}

/// The metadata-claim key of one custom-emoji name (`e` prefix).
fn emoji_meta_key(guild_id: GuildId, name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(33 + name.len());
    key.push(b'e');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(name.as_bytes());
    key
}

/// The ban row a `MemberBanned` records. `until: None` is indefinite.
///
/// `lamport`/`event_id` name the ban event's position so a sync of content
/// authored before the ban is still accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BanRow {
    until: Option<u64>,
    reason: String,
    lamport: u64,
    event_id: EventId,
}

/// The row a `MemberTimedOut` records. `until` is an absolute timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TimeoutRow {
    until: u64,
    reason: String,
    lamport: u64,
    event_id: EventId,
}

fn ban_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    author_key(guild_id, author)
}

fn ban_meta_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(65);
    key.push(b'b');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

fn timeout_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    author_key(guild_id, author)
}

fn timeout_meta_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(65);
    key.push(b't');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

fn layout_meta_key(guild_id: GuildId, channel_id: ChannelId) -> Vec<u8> {
    let mut key = Vec::with_capacity(49);
    key.push(b'l');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(channel_id.as_bytes());
    key
}

fn thread_meta_key(guild_id: GuildId, channel_id: ChannelId) -> Vec<u8> {
    let mut key = Vec::with_capacity(49);
    key.push(b't');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(channel_id.as_bytes());
    key
}

fn category_meta_key(guild_id: GuildId, category_id: ChannelId) -> Vec<u8> {
    let mut key = Vec::with_capacity(49);
    key.push(b'k');
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(category_id.as_bytes());
    key
}

/// Sidebar order for a channel: uncategorised ones first, then by the parent
/// category's creation time and name, then by channel name.
fn view_sort_key(
    view: &ChannelView,
    ranks: &HashMap<ChannelId, (u64, String)>,
) -> (u8, u64, String, String) {
    match view.parent {
        None => (0, 0, String::new(), view.name.clone()),
        Some(parent) => {
            let (created_at, name) = ranks
                .get(&parent)
                .cloned()
                .unwrap_or((u64::MAX, String::new()));
            (1, created_at, name, view.name.clone())
        }
    }
}

fn current_metadata(txn: &WriteTransaction, key: &[u8]) -> Result<Option<EventSource>> {
    let table = txn.open_table(META_SOURCE)?;
    match table.get(key)? {
        Some(value) => Ok(Some(postcard::from_bytes::<EventSource>(value.value())?)),
        None => Ok(None),
    }
}

/// Claim a metadata row for `source`. Returns false when an equal or newer
/// event already owns it.
fn claim_metadata(txn: &WriteTransaction, key: &[u8], source: EventSource) -> Result<bool> {
    if current_metadata(txn, key)?.is_some_and(|old| !source.is_newer_than(old)) {
        return Ok(false);
    }
    let mut table = txn.open_table(META_SOURCE)?;
    let value = postcard::to_allocvec(&source)?;
    table.insert(key, value.as_slice())?;
    Ok(true)
}

/// Write the meta-shard rows for one event.
///
/// Every event contributes its global id directory entry. A creation event
/// additionally owns the guild's row in `GUILDS`; the claim is kept in the same
/// shard so the two can be written in one transaction and a wiped meta shard
/// rebuilds both together.
fn insert_meta_event_indexes(
    txn: &WriteTransaction,
    event_id: EventId,
    guild_id: GuildId,
    location: EventLocation,
    event: &SignedEvent,
) -> Result<()> {
    let body = &event.body;
    {
        let event_ref = EventRef { guild_id, location };
        let mut table = txn.open_table(EVENTS_BY_ID)?;
        table.insert(
            event_id.as_bytes().as_slice(),
            event_ref.to_bytes().as_slice(),
        )?;
    }

    if let EventKind::GuildCreated { name } = &body.kind {
        let source = EventSource {
            lamport: body.lamport,
            event_id,
            removed: false,
        };
        if claim_metadata(txn, &guild_meta_key(guild_id), source)? {
            let guild = GuildMeta {
                id: guild_id,
                name: name.trim().to_string(),
                founder: body.author,
                created_at: body.timestamp,
            };
            let mut table = txn.open_table(GUILDS)?;
            let value = postcard::to_allocvec(&guild)?;
            table.insert(guild_id.as_bytes().as_slice(), value.as_slice())?;
        }
    }

    // Ownership is guild metadata, so the transfer converges through the same
    // claim as every other guild row. `validate_import` has already refused a
    // transfer signed by anybody but the current founder.
    if let EventKind::OwnershipTransferred { target } = &body.kind {
        let source = EventSource {
            lamport: body.lamport,
            event_id,
            removed: false,
        };
        if claim_metadata(txn, &guild_meta_key(guild_id), source)? {
            let existing = {
                let table = txn.open_table(GUILDS)?;
                match table.get(guild_id.as_bytes().as_slice())? {
                    Some(value) => Some(postcard::from_bytes::<GuildMeta>(value.value())?),
                    None => None,
                }
            };
            if let Some(mut guild) = existing {
                guild.founder = *target;
                let mut table = txn.open_table(GUILDS)?;
                let value = postcard::to_allocvec(&guild)?;
                table.insert(guild_id.as_bytes().as_slice(), value.as_slice())?;
            }
        }
    }
    Ok(())
}

/// Advance one author's head for an event that is about to be indexed.
///
/// Shared by the write path and the import batch's projection so the in-memory
/// view a queued event validates against cannot drift from the row redb will
/// hold after the commit.
fn advance_author_state(old: AuthorState, body: &EventBody, event_id: EventId) -> AuthorState {
    let is_latest = body.seq >= old.next_seq;
    AuthorState {
        next_seq: old.next_seq.max(body.seq.saturating_add(1)),
        last_lamport: old.last_lamport.max(body.lamport),
        prev: if is_latest { Some(event_id) } else { old.prev },
    }
}

/// Write the per-guild index rows for one event into that guild's shard.
///
/// The global `EVENTS_BY_ID` directory and the `GUILDS` row are written by
/// [`insert_meta_event_indexes`] instead, because they live in the meta shard.
fn insert_guild_event_indexes(
    txn: &WriteTransaction,
    event_id: EventId,
    location: EventLocation,
    event: &SignedEvent,
    record_conflict: bool,
) -> Result<()> {
    let body = &event.body;
    let location_bytes = location.to_bytes();
    let source = EventSource {
        lamport: body.lamport,
        event_id,
        removed: false,
    };

    {
        let mut table = txn.open_table(EVENTS_BY_GUILD)?;
        let key = guild_event_key(body.guild_id, body.lamport, event_id);
        table.insert(key.as_slice(), location_bytes.as_slice())?;
    }
    if let Some(channel_id) = body.channel_id {
        let mut table = txn.open_table(EVENTS_BY_CHANNEL)?;
        let key = channel_event_key(body.guild_id, channel_id, body.lamport, event_id);
        table.insert(key.as_slice(), location_bytes.as_slice())?;
    }

    let old_state = {
        let table = txn.open_table(AUTHOR_STATE)?;
        let key = author_key(body.guild_id, body.author);
        match table.get(key.as_slice())? {
            Some(value) => postcard::from_bytes(value.value())?,
            None => AuthorState::default(),
        }
    };
    // A log written before the link rule existed can still hold a fork. It is
    // indexed, because the log is canonical and a record on disk must not make
    // the store unopenable, but the break is recorded so equivocation stays
    // visible. New imports are refused before they reach this writer, and a
    // replay never records one: it re-applies events the head has already
    // moved past, which would look like a conflict on every event.
    if record_conflict && old_state.next_seq > 0 && body.prev != old_state.prev {
        let key = author_key(body.guild_id, body.author);
        let count = {
            let table = txn.open_table(AUTHOR_CONFLICT)?;
            match table.get(key.as_slice())? {
                Some(value) => postcard::from_bytes::<PrevConflict>(value.value())?.count,
                None => 0,
            }
        };
        let conflict = PrevConflict {
            guild_id: body.guild_id,
            author: body.author,
            expected: old_state.prev,
            prev: body.prev,
            event_id,
            seq: body.seq,
            lamport: body.lamport,
            count: count.saturating_add(1),
        };
        let mut table = txn.open_table(AUTHOR_CONFLICT)?;
        let value = postcard::to_allocvec(&conflict)?;
        table.insert(key.as_slice(), value.as_slice())?;
    }
    let new_state = advance_author_state(old_state, body, event_id);
    {
        let mut table = txn.open_table(AUTHOR_STATE)?;
        let key = author_key(body.guild_id, body.author);
        let value = postcard::to_allocvec(&new_state)?;
        table.insert(key.as_slice(), value.as_slice())?;
    }

    let old_clock = {
        let table = txn.open_table(GUILD_CLOCK)?;
        match table.get(body.guild_id.as_bytes().as_slice())? {
            Some(value) => postcard::from_bytes::<GuildClock>(value.value())?,
            None => GuildClock::default(),
        }
    };
    let new_clock = GuildClock {
        last_lamport: old_clock.last_lamport.max(body.lamport),
    };
    {
        let mut table = txn.open_table(GUILD_CLOCK)?;
        let value = postcard::to_allocvec(&new_clock)?;
        table.insert(body.guild_id.as_bytes().as_slice(), value.as_slice())?;
    }

    let member_claim_key = member_meta_key(body.guild_id, body.author);

    // Membership as a timeline, independent of renames: it answers "was this
    // author on the roster at this position" without folding the whole log.
    match &body.kind {
        EventKind::MemberJoined { .. } => {
            write_member_history(
                txn,
                body.guild_id,
                body.author,
                body.lamport,
                event_id,
                true,
            )?;
        }
        EventKind::MemberJoinedV2 { .. } => {
            write_member_history(
                txn,
                body.guild_id,
                body.author,
                body.lamport,
                event_id,
                true,
            )?;
            // The first proof-backed join is the point this guild starts
            // enforcing admission, even when no `RosterAdopted` marker exists.
            write_roster_marker(txn, body.guild_id, event_id)?;
        }
        EventKind::MemberLeft => {
            write_member_history(
                txn,
                body.guild_id,
                body.author,
                body.lamport,
                event_id,
                false,
            )?;
        }
        // A kick and a ban end the *target*'s roster row exactly like a leave,
        // so an older `MemberJoined` cannot resurrect the member.
        EventKind::MemberKicked { target, .. } | EventKind::MemberBanned { target, .. } => {
            write_member_history(txn, body.guild_id, *target, body.lamport, event_id, false)?;
        }
        EventKind::RoleAssigned { role_id, target } => {
            write_role_history(
                txn,
                body.guild_id,
                *role_id,
                *target,
                body.lamport,
                event_id,
                true,
            )?;
        }
        EventKind::RoleRevoked { role_id, target } => {
            write_role_history(
                txn,
                body.guild_id,
                *role_id,
                *target,
                body.lamport,
                event_id,
                false,
            )?;
        }
        _ => {}
    }

    match &body.kind {
        // The guild directory row lives in the meta shard, written by
        // `insert_meta_event_indexes`; the guild shard only records the
        // generic indexes above for a creation event.
        EventKind::GuildCreated { .. } => {}
        EventKind::ChannelCreated { name } => {
            if let Some(channel_id) = body.channel_id {
                let key = channel_meta_key(body.guild_id, channel_id);
                if claim_metadata(txn, &key, source)? {
                    let channel = ChannelMeta {
                        id: channel_id,
                        guild_id: body.guild_id,
                        name: name.trim().to_string(),
                        created_by: body.author,
                        created_at: body.timestamp,
                    };
                    let mut table = txn.open_table(CHANNELS)?;
                    let value = postcard::to_allocvec(&channel)?;
                    table.insert(
                        channel_key(body.guild_id, channel_id).as_slice(),
                        value.as_slice(),
                    )?;
                }
            }
        }
        EventKind::CategoryCreated { name } => {
            if let Some(category_id) = body.channel_id {
                let key = category_meta_key(body.guild_id, category_id);
                if claim_metadata(txn, &key, source)? {
                    let category = CategoryMeta {
                        id: category_id,
                        guild_id: body.guild_id,
                        name: name.trim().to_string(),
                        created_by: body.author,
                        created_at: body.timestamp,
                    };
                    let mut table = txn.open_table(CATEGORIES)?;
                    let value = postcard::to_allocvec(&category)?;
                    table.insert(
                        channel_key(body.guild_id, category_id).as_slice(),
                        value.as_slice(),
                    )?;
                }
            }
        }
        EventKind::ChannelCreatedV2 { name, kind, parent } => {
            if let Some(channel_id) = body.channel_id {
                let key = channel_meta_key(body.guild_id, channel_id);
                if claim_metadata(txn, &key, source)? {
                    let channel = ChannelMeta {
                        id: channel_id,
                        guild_id: body.guild_id,
                        name: name.trim().to_string(),
                        created_by: body.author,
                        created_at: body.timestamp,
                    };
                    let mut table = txn.open_table(CHANNELS)?;
                    let value = postcard::to_allocvec(&channel)?;
                    table.insert(
                        channel_key(body.guild_id, channel_id).as_slice(),
                        value.as_slice(),
                    )?;
                }
                let layout_key = layout_meta_key(body.guild_id, channel_id);
                if claim_metadata(txn, &layout_key, source)? {
                    let layout = ChannelLayout {
                        kind: *kind,
                        parent: *parent,
                    };
                    let mut table = txn.open_table(CHANNEL_LAYOUT)?;
                    let value = postcard::to_allocvec(&layout)?;
                    table.insert(
                        channel_key(body.guild_id, channel_id).as_slice(),
                        value.as_slice(),
                    )?;
                }
            }
        }
        EventKind::ChannelCreatedV3 {
            name,
            kind,
            parent,
            parent_message,
        } => {
            if let Some(channel_id) = body.channel_id {
                let key = channel_meta_key(body.guild_id, channel_id);
                if claim_metadata(txn, &key, source)? {
                    let channel = ChannelMeta {
                        id: channel_id,
                        guild_id: body.guild_id,
                        name: name.trim().to_string(),
                        created_by: body.author,
                        created_at: body.timestamp,
                    };
                    let mut table = txn.open_table(CHANNELS)?;
                    let value = postcard::to_allocvec(&channel)?;
                    table.insert(
                        channel_key(body.guild_id, channel_id).as_slice(),
                        value.as_slice(),
                    )?;
                }
                let layout_key = layout_meta_key(body.guild_id, channel_id);
                if claim_metadata(txn, &layout_key, source)? {
                    let layout = ChannelLayout {
                        kind: *kind,
                        parent: *parent,
                    };
                    let mut table = txn.open_table(CHANNEL_LAYOUT)?;
                    let value = postcard::to_allocvec(&layout)?;
                    table.insert(
                        channel_key(body.guild_id, channel_id).as_slice(),
                        value.as_slice(),
                    )?;
                }
                if let Some(parent_message) = parent_message {
                    let parent_key = thread_meta_key(body.guild_id, channel_id);
                    if claim_metadata(txn, &parent_key, source)? {
                        let mut table = txn.open_table(THREAD_PARENT)?;
                        table.insert(
                            channel_key(body.guild_id, channel_id).as_slice(),
                            parent_message.as_bytes().as_slice(),
                        )?;
                    }
                }
            }
        }
        EventKind::ChannelRenamed { target, name } => {
            let key = channel_meta_key(body.guild_id, *target);
            let existing = {
                let table = txn.open_table(CHANNELS)?;
                match table.get(channel_key(body.guild_id, *target).as_slice())? {
                    Some(value) => Some(postcard::from_bytes::<ChannelMeta>(value.value())?),
                    None => None,
                }
            };
            if claim_metadata(txn, &key, source)?
                && let Some(mut channel) = existing
            {
                channel.name = name.trim().to_string();
                let mut table = txn.open_table(CHANNELS)?;
                let value = postcard::to_allocvec(&channel)?;
                table.insert(
                    channel_key(body.guild_id, *target).as_slice(),
                    value.as_slice(),
                )?;
            }
        }
        EventKind::ChannelMoved { target, parent } => {
            let key = layout_meta_key(body.guild_id, *target);
            let existing = {
                let table = txn.open_table(CHANNEL_LAYOUT)?;
                match table.get(channel_key(body.guild_id, *target).as_slice())? {
                    Some(value) => postcard::from_bytes::<ChannelLayout>(value.value())?,
                    None => ChannelLayout::default(),
                }
            };
            if claim_metadata(txn, &key, source)? {
                let layout = ChannelLayout {
                    kind: existing.kind,
                    parent: *parent,
                };
                let mut table = txn.open_table(CHANNEL_LAYOUT)?;
                let value = postcard::to_allocvec(&layout)?;
                table.insert(
                    channel_key(body.guild_id, *target).as_slice(),
                    value.as_slice(),
                )?;
            }
        }
        EventKind::MemberJoined { display_name }
        | EventKind::MemberJoinedV2 { display_name, .. }
        | EventKind::MemberRenamed { display_name } => {
            // Membership is event-backed: a roster row only comes from a
            // joining or renaming event. Ordinary traffic (messages,
            // reactions, profile updates) never creates one. A rename is
            // allowed to create the row so that a rename which arrives before
            // its join still converges on the same name; once the join is
            // seen, `list_members` agrees either way.
            if claim_metadata(txn, &member_claim_key, source)? {
                let existing = {
                    let table = txn.open_table(MEMBERS)?;
                    match table.get(member_key(body.guild_id, body.author).as_slice())? {
                        Some(value) => Some(postcard::from_bytes::<MemberInfo>(value.value())?),
                        None => None,
                    }
                };
                let member = MemberInfo {
                    guild_id: body.guild_id,
                    author: body.author,
                    display_name: display_name.trim().to_string(),
                    // A rename or repeated join keeps the original join time.
                    joined_at: existing
                        .map(|member| member.joined_at)
                        .unwrap_or(body.timestamp),
                };
                let mut table = txn.open_table(MEMBERS)?;
                let value = postcard::to_allocvec(&member)?;
                table.insert(
                    member_key(body.guild_id, body.author).as_slice(),
                    value.as_slice(),
                )?;
            }
        }
        EventKind::MemberLeft => {
            let source = EventSource {
                removed: true,
                ..source
            };
            if claim_metadata(txn, &member_claim_key, source)? {
                let mut table = txn.open_table(MEMBERS)?;
                table.remove(member_key(body.guild_id, body.author).as_slice())?;
            }
        }
        // A kick and a ban tombstone the *target*'s roster row, not the
        // actor's. The claim is the same `(lamport, event_id)` tuple, so a
        // `MemberJoined` older than the kick cannot recreate the row.
        EventKind::MemberKicked { target, .. } => {
            let removed = EventSource {
                removed: true,
                ..source
            };
            if claim_metadata(txn, &member_meta_key(body.guild_id, *target), removed)? {
                let mut table = txn.open_table(MEMBERS)?;
                table.remove(member_key(body.guild_id, *target).as_slice())?;
            }
        }
        EventKind::MemberBanned {
            target,
            until,
            reason,
        } => {
            let removed = EventSource {
                removed: true,
                ..source
            };
            if claim_metadata(txn, &member_meta_key(body.guild_id, *target), removed)? {
                let mut table = txn.open_table(MEMBERS)?;
                table.remove(member_key(body.guild_id, *target).as_slice())?;
            }
            if claim_metadata(txn, &ban_meta_key(body.guild_id, *target), source)? {
                let row = BanRow {
                    until: *until,
                    reason: reason.trim().to_string(),
                    lamport: body.lamport,
                    event_id,
                };
                let mut table = txn.open_table(BANS)?;
                let value = postcard::to_allocvec(&row)?;
                table.insert(ban_key(body.guild_id, *target).as_slice(), value.as_slice())?;
            }
        }
        EventKind::MemberTimedOut {
            target,
            until,
            reason,
        } => {
            if claim_metadata(txn, &timeout_meta_key(body.guild_id, *target), source)? {
                let row = TimeoutRow {
                    until: *until,
                    reason: reason.trim().to_string(),
                    lamport: body.lamport,
                    event_id,
                };
                let mut table = txn.open_table(TIMEOUTS)?;
                let value = postcard::to_allocvec(&row)?;
                table.insert(
                    timeout_key(body.guild_id, *target).as_slice(),
                    value.as_slice(),
                )?;
            }
        }
        EventKind::RoleCreated {
            role_id,
            name,
            colour,
            position,
            permissions,
            hoist,
        }
        | EventKind::RoleUpdated {
            role_id,
            name,
            colour,
            position,
            permissions,
            hoist,
        } => {
            let key = role_meta_key(body.guild_id, *role_id);
            if claim_metadata(txn, &key, source)? {
                let role = Role {
                    id: *role_id,
                    name: name.trim().to_string(),
                    colour: *colour,
                    position: *position,
                    permissions: *permissions,
                    hoist: *hoist,
                };
                let mut table = txn.open_table(ROLES)?;
                let value = postcard::to_allocvec(&role)?;
                table.insert(
                    role_key(body.guild_id, *role_id).as_slice(),
                    value.as_slice(),
                )?;
            }
        }
        EventKind::RoleDeleted { role_id } => {
            let key = role_meta_key(body.guild_id, *role_id);
            let removed = EventSource {
                removed: true,
                ..source
            };
            if claim_metadata(txn, &key, removed)? {
                let mut table = txn.open_table(ROLES)?;
                table.remove(role_key(body.guild_id, *role_id).as_slice())?;
            }
        }
        EventKind::RoleAssigned { role_id, target } => {
            let key = role_assign_meta_key(body.guild_id, *target, *role_id);
            if claim_metadata(txn, &key, source)? {
                let mut table = txn.open_table(ROLE_ASSIGN)?;
                table.insert(
                    role_assign_key(body.guild_id, *target, *role_id).as_slice(),
                    [1u8].as_slice(),
                )?;
            }
        }
        EventKind::RoleRevoked { role_id, target } => {
            let key = role_assign_meta_key(body.guild_id, *target, *role_id);
            let removed = EventSource {
                removed: true,
                ..source
            };
            if claim_metadata(txn, &key, removed)? {
                let mut table = txn.open_table(ROLE_ASSIGN)?;
                table.remove(role_assign_key(body.guild_id, *target, *role_id).as_slice())?;
            }
        }
        EventKind::ChannelOverrideSet {
            role_id,
            target,
            allow,
            deny,
        } => {
            let key = role_override_meta_key(body.guild_id, *target, *role_id);
            if claim_metadata(txn, &key, source)? {
                // A bit in both masks is a deny: clear it from allow so two
                // peers cannot disagree about the raw row.
                let role_override = RoleOverride {
                    role_id: *role_id,
                    target: *target,
                    allow: *allow & !*deny,
                    deny: *deny,
                };
                let mut table = txn.open_table(ROLE_OVERRIDE)?;
                let value = postcard::to_allocvec(&role_override)?;
                table.insert(
                    role_override_key(body.guild_id, *target, *role_id).as_slice(),
                    value.as_slice(),
                )?;
            }
        }
        EventKind::ChannelOverrideCleared { role_id, target } => {
            let key = role_override_meta_key(body.guild_id, *target, *role_id);
            let removed = EventSource {
                removed: true,
                ..source
            };
            if claim_metadata(txn, &key, removed)? {
                let mut table = txn.open_table(ROLE_OVERRIDE)?;
                table.remove(role_override_key(body.guild_id, *target, *role_id).as_slice())?;
            }
        }
        EventKind::CustomEmojiCreated {
            name,
            image,
            animated,
            kind,
        } => {
            let key = emoji_meta_key(body.guild_id, name);
            if claim_metadata(txn, &key, source)? {
                let row = EmojiRow {
                    image: *image,
                    animated: *animated,
                    kind: *kind,
                    lamport: body.lamport,
                    event_id,
                };
                let mut table = txn.open_table(CUSTOM_EMOJI)?;
                let value = postcard::to_allocvec(&row)?;
                table.insert(emoji_key(body.guild_id, name).as_slice(), value.as_slice())?;
            }
        }
        EventKind::CustomEmojiDeleted { name } => {
            let key = emoji_meta_key(body.guild_id, name);
            let removed = EventSource {
                removed: true,
                ..source
            };
            // The tombstone wins over every earlier create, so an older create
            // that arrives later cannot resurrect the name.
            if claim_metadata(txn, &key, removed)? {
                let mut table = txn.open_table(CUSTOM_EMOJI)?;
                table.remove(emoji_key(body.guild_id, name).as_slice())?;
            }
        }
        // Messages and their modifications carry no metadata of their own: the
        // event index is enough, and edits/deletes are folded at render time.
        // A purge is the same shape; the fold decides whether it applies.
        // `OwnershipTransferred` writes the guild row in the meta shard.
        // An unknown kind is indexed without being applied.
        EventKind::Message { .. }
        | EventKind::MessageV2 { .. }
        | EventKind::MessageV3 { .. }
        | EventKind::MessageEdited { .. }
        | EventKind::MessageDeleted { .. }
        | EventKind::MessagePurged { .. }
        | EventKind::ReactionAdded { .. }
        | EventKind::ReactionRemoved { .. }
        | EventKind::MemberProfileUpdated { .. }
        | EventKind::MemberProfileUpdatedV2 { .. }
        | EventKind::DirectMessageOpened { .. }
        | EventKind::OwnershipTransferred { .. } => {}
        EventKind::Unknown { tag, payload } if *tag == ROSTER_ADOPTED_KIND_TAG => {
            // The marker is carried as an unknown kind until a release claims
            // the tag for a real variant. Peers that predate it store and
            // forward it without applying it, which is the compatibility rule
            // every newer kind follows.
            if let Some(adoption) = roster_adoption_from(body, event_id, payload)? {
                let key = roster_adoption_meta_key(body.guild_id);
                if claim_metadata(txn, &key, source)? {
                    let mut table = txn.open_table(ROSTER_ADOPTION)?;
                    let value = postcard::to_allocvec(&adoption)?;
                    table.insert(body.guild_id.as_bytes().as_slice(), value.as_slice())?;
                }
            }
        }
        EventKind::Unknown { .. } => {}
        EventKind::ReadUpTo { event_id } => {
            if let Some(channel_id) = body.channel_id {
                let cursor = SyncCursor {
                    lamport: body.lamport,
                    event_id: Some(*event_id),
                };
                let key = read_key(body.guild_id, channel_id, body.author);
                let mut table = txn.open_table(READ_STATE)?;
                let existing = match table.get(key.as_slice())? {
                    Some(value) => postcard::from_bytes::<SyncCursor>(value.value())?,
                    None => SyncCursor::start(),
                };
                if existing.is_before(cursor.lamport, *event_id) {
                    let value = postcard::to_allocvec(&cursor)?;
                    table.insert(key.as_slice(), value.as_slice())?;
                }
            }
        }
        // Friend events are folded by the daemon's social graph from the log
        // itself; they add no store-side index row.
        EventKind::FriendRequested { .. } | EventKind::FriendResponded { .. } => {}
    }

    update_derived_indexes(txn, body, event_id)?;
    Ok(())
}

/// Maintain the small derived indexes `member_profile` and the DM list read.
///
/// Every row here is a pure function of the event log, so recovery replay
/// rebuilds it from scratch after a lost shard, and the one-time backfill does
/// the same for a shard written before these tables existed. Keeping them in
/// the same write transaction as the event index is what makes that true.
fn update_derived_indexes(
    txn: &WriteTransaction,
    body: &EventBody,
    event_id: EventId,
) -> Result<()> {
    let guild_id = body.guild_id;
    let activity_key = member_key(guild_id, body.author);
    let mut activity = {
        let table = txn.open_table(AUTHOR_ACTIVITY)?;
        match table.get(activity_key.as_slice())? {
            Some(value) => postcard::from_bytes(value.value())?,
            None => AuthorActivity::default(),
        }
    };
    activity.last_activity = activity.last_activity.max(body.timestamp);

    match &body.kind {
        EventKind::Message { .. } | EventKind::MessageV2 { .. } | EventKind::MessageV3 { .. } => {
            {
                let mut table = txn.open_table(MESSAGE_AUTHOR)?;
                table.insert(
                    message_id_key(guild_id, event_id).as_slice(),
                    body.author.as_bytes().as_slice(),
                )?;
            }
            // A delete that arrived before its target left this tombstone. It
            // only counts when the deleter is the message's author, which is
            // the same rule `timeline` applies.
            let deleted = {
                let table = txn.open_table(MESSAGE_DELETED)?;
                table
                    .get(message_id_author_key(guild_id, event_id, body.author).as_slice())?
                    .is_some()
            };
            if !deleted {
                activity.message_count = activity.message_count.saturating_add(1);
            }
        }
        EventKind::MessageEdited { target, body: text } => {
            let key = message_id_author_key(guild_id, *target, body.author);
            let current = {
                let table = txn.open_table(MESSAGE_EDITS)?;
                match table.get(key.as_slice())? {
                    Some(value) => Some(postcard::from_bytes::<EditRecord>(value.value())?),
                    None => None,
                }
            };
            if current.as_ref().is_none_or(|current| {
                (body.lamport, event_id) > (current.lamport, current.event_id)
            }) {
                let record = EditRecord {
                    lamport: body.lamport,
                    event_id,
                    body: text.clone(),
                };
                let value = postcard::to_allocvec(&record)?;
                let mut table = txn.open_table(MESSAGE_EDITS)?;
                table.insert(key.as_slice(), value.as_slice())?;
            }
        }
        EventKind::MessageDeleted { target } => {
            let target_author = {
                let table = txn.open_table(MESSAGE_AUTHOR)?;
                table
                    .get(message_id_key(guild_id, *target).as_slice())?
                    .map(|value| value.value().to_vec())
            };
            if target_author.as_deref() == Some(body.author.as_bytes().as_slice()) {
                activity.message_count = activity.message_count.saturating_sub(1);
            }
            let mut table = txn.open_table(MESSAGE_DELETED)?;
            table.insert(
                message_id_author_key(guild_id, *target, body.author).as_slice(),
                [1u8].as_slice(),
            )?;
        }
        // A purge hides the message for everyone, so the tombstone is keyed by
        // the *message's* author, not the moderator's. `search` looks it up
        // with that key, and the timeline treats the message as deleted.
        EventKind::MessagePurged { target, .. } => {
            let target_author = {
                let table = txn.open_table(MESSAGE_AUTHOR)?;
                table
                    .get(message_id_key(guild_id, *target).as_slice())?
                    .map(|value| value.value().to_vec())
            };
            if let Some(target_author) = target_author {
                let target_author = AuthorId::from_slice(&target_author)?;
                let mut table = txn.open_table(MESSAGE_DELETED)?;
                table.insert(
                    message_id_author_key(guild_id, *target, target_author).as_slice(),
                    [1u8].as_slice(),
                )?;
                if target_author == body.author {
                    activity.message_count = activity.message_count.saturating_sub(1);
                } else {
                    // The purger's activity row is the one this function
                    // writes at the end; decrement the message author's row
                    // separately.
                    let key = member_key(guild_id, target_author);
                    let current = {
                        let table = txn.open_table(AUTHOR_ACTIVITY)?;
                        match table.get(key.as_slice())? {
                            Some(value) => {
                                Some(postcard::from_bytes::<AuthorActivity>(value.value())?)
                            }
                            None => None,
                        }
                    };
                    if let Some(mut target_activity) = current {
                        target_activity.message_count =
                            target_activity.message_count.saturating_sub(1);
                        let value = postcard::to_allocvec(&target_activity)?;
                        let mut table = txn.open_table(AUTHOR_ACTIVITY)?;
                        table.insert(key.as_slice(), value.as_slice())?;
                    }
                }
            }
        }
        EventKind::MemberProfileUpdated {
            about,
            pronouns,
            links,
        } => {
            upsert_profile(txn, body, event_id, about, pronouns, links, None)?;
        }
        EventKind::MemberProfileUpdatedV2 {
            about,
            pronouns,
            links,
            avatar,
        } => {
            upsert_profile(txn, body, event_id, about, pronouns, links, Some(*avatar))?;
        }
        EventKind::DirectMessageOpened { peer, dm } => {
            let row = DmAnnouncement {
                dm: *dm,
                author: body.author,
                peer: *peer,
                timestamp: body.timestamp,
            };
            let value = postcard::to_allocvec(&row)?;
            let mut table = txn.open_table(DM_ANNOUNCEMENTS)?;
            table.insert(
                dm_announcement_key(guild_id, body.lamport, event_id).as_slice(),
                value.as_slice(),
            )?;
        }
        _ => {}
    }

    let mut table = txn.open_table(AUTHOR_ACTIVITY)?;
    let value = postcard::to_allocvec(&activity)?;
    table.insert(activity_key.as_slice(), value.as_slice())?;
    Ok(())
}

/// Store a profile event when it is newer than the row already held.
fn upsert_profile(
    txn: &WriteTransaction,
    body: &EventBody,
    event_id: EventId,
    about: &str,
    pronouns: &str,
    links: &[String],
    avatar: Option<AttachmentId>,
) -> Result<()> {
    let key = member_key(body.guild_id, body.author);
    let current = {
        let table = txn.open_table(PROFILES)?;
        match table.get(key.as_slice())? {
            Some(value) => Some(postcard::from_bytes::<ProfileRecord>(value.value())?),
            None => None,
        }
    };
    if let Some(current) = current
        && (current.lamport, current.event_id) >= (body.lamport, event_id)
    {
        return Ok(());
    }
    let record = ProfileRecord {
        lamport: body.lamport,
        event_id,
        about: about.to_string(),
        pronouns: pronouns.to_string(),
        links: links.to_vec(),
        avatar,
        updated_at: body.timestamp,
    };
    let value = postcard::to_allocvec(&record)?;
    let mut table = txn.open_table(PROFILES)?;
    table.insert(key.as_slice(), value.as_slice())?;
    Ok(())
}

fn message_id_key(guild_id: GuildId, event_id: EventId) -> Vec<u8> {
    let mut key = Vec::with_capacity(64);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(event_id.as_bytes());
    key
}

fn message_id_author_key(guild_id: GuildId, target: EventId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(96);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(target.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

fn dm_announcement_key(guild_id: GuildId, lamport: u64, event_id: EventId) -> Vec<u8> {
    guild_event_key(guild_id, lamport, event_id)
}

fn guild_dir(root: &Path, guild_id: GuildId) -> PathBuf {
    root.join("guilds").join(guild_id.to_hex())
}

fn author_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(64);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

fn member_key(guild_id: GuildId, author: AuthorId) -> Vec<u8> {
    author_key(guild_id, author)
}

fn read_key(guild_id: GuildId, channel_id: ChannelId, author: AuthorId) -> Vec<u8> {
    let mut key = Vec::with_capacity(80);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(channel_id.as_bytes());
    key.extend_from_slice(author.as_bytes());
    key
}

fn channel_key(guild_id: GuildId, channel_id: ChannelId) -> Vec<u8> {
    let mut key = Vec::with_capacity(48);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(channel_id.as_bytes());
    key
}

fn channel_prefix(guild_id: GuildId, channel_id: ChannelId) -> Vec<u8> {
    channel_key(guild_id, channel_id)
}

fn guild_event_key(guild_id: GuildId, lamport: u64, event_id: EventId) -> Vec<u8> {
    let mut key = Vec::with_capacity(72);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(&lamport.to_be_bytes());
    key.extend_from_slice(event_id.as_bytes());
    key
}

fn channel_event_key(
    guild_id: GuildId,
    channel_id: ChannelId,
    lamport: u64,
    event_id: EventId,
) -> Vec<u8> {
    let mut key = Vec::with_capacity(88);
    key.extend_from_slice(guild_id.as_bytes());
    key.extend_from_slice(channel_id.as_bytes());
    key.extend_from_slice(&lamport.to_be_bytes());
    key.extend_from_slice(event_id.as_bytes());
    key
}

fn random_guild_id() -> GuildId {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    GuildId(bytes)
}

fn random_channel_id() -> ChannelId {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    ChannelId(bytes)
}

/// A fresh role id that can never collide with the guild's derived
/// `@everyone` id (§2.3). The retry is a guard, not a distribution fix.
fn random_role_id(guild_id: GuildId) -> RoleId {
    let everyone = everyone_role_id(guild_id);
    loop {
        let mut bytes = [0u8; 16];
        OsRng.fill_bytes(&mut bytes);
        let role_id = RoleId(bytes);
        if role_id != everyone {
            return role_id;
        }
    }
}

fn validate_name<'a>(name: &'a str, kind: &str) -> Result<&'a str> {
    // Check the raw value, not the trimmed one. Trimming a multi-megabyte
    // string down to 100 bytes and then storing the original would let a peer
    // import an event whose name fills the index and the screen.
    if name.len() > MAX_NAME_BYTES {
        return Err(
            CoreError::InvalidInput(format!("{kind} exceeds {MAX_NAME_BYTES} bytes")).into(),
        );
    }
    if contains_unsafe_display_chars(name) {
        return Err(CoreError::InvalidInput(format!(
            "{kind} contains control or bidi-format characters"
        ))
        .into());
    }
    let name = name.trim();
    if name.is_empty() {
        return Err(CoreError::InvalidInput(format!("{kind} cannot be empty")).into());
    }
    Ok(name)
}

/// A role name is a display string with its own, tighter cap (§3.5).
///
/// The raw value is checked, not the trimmed one, so a peer cannot import a
/// megabyte of leading spaces that the store then trims to 64 bytes.
fn validate_role_name(name: &str) -> Result<&str> {
    if name.len() > MAX_ROLE_NAME_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "role name exceeds {MAX_ROLE_NAME_BYTES} bytes"
        ))
        .into());
    }
    if contains_unsafe_display_chars(name) {
        return Err(CoreError::InvalidInput(
            "role name contains control or bidi-format characters".to_string(),
        )
        .into());
    }
    let name = name.trim();
    if name.is_empty() {
        return Err(CoreError::InvalidInput("role name cannot be empty".to_string()).into());
    }
    Ok(name)
}

/// A moderation reason may be empty, but it is bounded and display-safe.
fn validate_reason(reason: &str) -> Result<()> {
    if reason.len() > MAX_REASON_BYTES {
        return Err(CoreError::InvalidInput(format!(
            "moderation reason exceeds {MAX_REASON_BYTES} bytes"
        ))
        .into());
    }
    if contains_unsafe_display_chars(reason) {
        return Err(CoreError::InvalidInput(
            "moderation reason contains control or bidi-format characters".to_string(),
        )
        .into());
    }
    Ok(())
}

/// `until` is an absolute Unix timestamp, checked against the event's own
/// timestamp so two peers agree and a replayed old event still validates.
///
/// The window is `(timestamp - 1, timestamp + 28 days)`: a deadline in the
/// past is inert, and an unbounded future one is a denial of service on every
/// reader's clock comparison (§3.4).
fn validate_until(until: u64, timestamp: u64) -> Result<()> {
    let latest = timestamp.saturating_add(MAX_TIMEOUT_SECS);
    if until <= timestamp.saturating_sub(1) || until > latest {
        return Err(CoreError::InvalidInput(format!(
            "moderation deadline must be within {MAX_TIMEOUT_SECS} seconds of the event"
        ))
        .into());
    }
    Ok(())
}

/// Report an internal store error through the public `Storage` boundary.
///
/// Every wrapper below funnels through this one function, so the conversion
/// cannot drift between methods.
fn core_result<T>(result: Result<T>) -> CoreResult<T> {
    result.map_err(Into::into)
}

/// Render an optional predecessor for an error message.
fn describe_event_id(id: Option<EventId>) -> String {
    match id {
        Some(id) => id.short(),
        None => "none".to_string(),
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // Closing the store is a page boundary: commit a batch that is still
        // open instead of leaving acknowledged events only in the page cache.
        // Errors are ignored here because a destructor cannot report them; the
        // durable log and the recovery cursor still repair the record on the
        // next open.
        if !std::thread::panicking()
            && self
                .pending_import
                .try_borrow()
                .is_ok_and(|batch| batch.is_some())
        {
            let _ = self.flush_import_batch();
        }
    }
}

impl Storage for Store {
    fn create_guild(&mut self, name: &str, identity: &Identity) -> CoreResult<CreatedGuild> {
        self.flush_import_batch()?;
        core_result(self.create_guild_inner(name, identity))
    }

    fn create_guild_with_id(
        &mut self,
        guild_id: GuildId,
        name: &str,
        display_name: &str,
        identity: &Identity,
    ) -> CoreResult<CreatedGuild> {
        self.flush_import_batch()?;
        core_result(self.create_guild_with_id_inner(guild_id, name, display_name, identity))
    }

    fn create_channel(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> CoreResult<ChannelMeta> {
        self.flush_import_batch()?;
        core_result(
            self.create_channel_inner(guild_id, name, identity)
                .map(|(channel, _)| channel),
        )
    }

    fn create_channel_with_event(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> CoreResult<(ChannelMeta, Option<SignedEvent>)> {
        self.flush_import_batch()?;
        core_result(
            self.create_channel_inner(guild_id, name, identity)
                .map(|(channel, event)| (channel, Some(event))),
        )
    }

    fn create_channel_in(
        &mut self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
        identity: &Identity,
    ) -> CoreResult<(ChannelMeta, Option<SignedEvent>)> {
        self.flush_import_batch()?;
        core_result(
            self.create_channel_in_inner(guild_id, name, kind, parent, identity)
                .map(|(channel, event)| (channel, Some(event))),
        )
    }

    fn create_thread(
        &mut self,
        guild_id: GuildId,
        name: &str,
        parent_message: EventId,
        identity: &Identity,
    ) -> CoreResult<(ChannelMeta, Option<SignedEvent>)> {
        self.flush_import_batch()?;
        core_result(
            self.create_thread_inner(guild_id, name, parent_message, identity)
                .map(|(channel, event)| (channel, Some(event))),
        )
    }

    fn list_threads(
        &self,
        guild_id: GuildId,
        parent_channel: Option<ChannelId>,
        parent_message: Option<EventId>,
    ) -> CoreResult<Vec<ThreadView>> {
        core_result(self.list_threads_inner(guild_id, parent_channel, parent_message))
    }

    fn rename_channel(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(
            self.rename_channel_inner(guild_id, channel_id, name, identity)
                .map(Some),
        )
    }

    fn move_channel(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(
            self.move_channel_inner(guild_id, channel_id, parent, identity)
                .map(Some),
        )
    }

    fn create_category(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> CoreResult<(CategoryMeta, Option<SignedEvent>)> {
        self.flush_import_batch()?;
        core_result(
            self.create_category_inner(guild_id, name, identity)
                .map(|(category, event)| (category, Some(event))),
        )
    }

    fn list_categories(&self, guild_id: GuildId) -> CoreResult<Vec<CategoryMeta>> {
        self.flush_import_batch()?;
        core_result(self.list_categories_inner(guild_id))
    }

    fn list_channel_views(&self, guild_id: GuildId) -> CoreResult<Vec<ChannelView>> {
        self.flush_import_batch()?;
        core_result(self.list_channel_views_inner(guild_id))
    }

    fn post_message(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.post_message_inner(guild_id, channel_id, body, identity))
    }

    fn post_message_rich(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.post_message_rich_inner(
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            attachments,
            identity,
        ))
    }

    fn edit_message(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.edit_message_inner(guild_id, target, body, identity))
    }

    fn delete_message(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.delete_message_inner(guild_id, target, identity))
    }

    fn add_reaction(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.add_reaction_inner(guild_id, target, emoji, identity))
    }

    fn remove_reaction(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.remove_reaction_inner(guild_id, target, emoji, identity))
    }

    fn mark_read(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.mark_read_inner(guild_id, channel_id, event_id, identity))
    }

    fn unread_counts(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> CoreResult<HashMap<ChannelId, usize>> {
        self.flush_import_batch()?;
        core_result(self.unread_counts_inner(guild_id, author))
    }

    fn import_event(&mut self, event: SignedEvent) -> CoreResult<bool> {
        core_result(self.import_event_inner(event))
    }

    fn has_event(&self, event_id: EventId) -> CoreResult<bool> {
        self.flush_import_batch()?;
        core_result(self.has_event_inner(event_id))
    }

    fn search_page(&self, guild_id: GuildId, query: &str, limit: usize) -> CoreResult<SearchPage> {
        self.flush_import_batch()?;
        core_result(self.search_inner(guild_id, query, limit))
    }

    fn events_after(
        &self,
        guild_id: GuildId,
        cursor: SyncCursor,
        limit: usize,
        max_bytes: usize,
    ) -> CoreResult<EventPage> {
        self.flush_import_batch()?;
        core_result(self.events_after_inner(guild_id, cursor, limit, max_bytes))
    }

    fn channel_events_after(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: SyncCursor,
        limit: usize,
        max_bytes: usize,
    ) -> CoreResult<EventPage> {
        self.flush_import_batch()?;
        core_result(self.channel_events_after_inner(guild_id, channel_id, cursor, limit, max_bytes))
    }

    fn attachment_visible_to(
        &self,
        guild_id: GuildId,
        viewer: AuthorId,
        attachment: AttachmentId,
    ) -> CoreResult<bool> {
        self.flush_import_batch()?;
        core_result(self.attachment_visible_to_inner(guild_id, viewer, attachment))
    }

    fn guild_lamport(&self, guild_id: GuildId) -> CoreResult<u64> {
        self.flush_import_batch()?;
        core_result(self.guild_lamport_inner(guild_id))
    }

    fn list_guilds(&self) -> CoreResult<Vec<GuildMeta>> {
        self.flush_import_batch()?;
        core_result(self.list_guilds_inner())
    }

    fn get_guild(&self, guild_id: GuildId) -> CoreResult<Option<GuildMeta>> {
        self.flush_import_batch()?;
        core_result(self.get_guild_inner(guild_id))
    }

    fn list_channels(&self, guild_id: GuildId) -> CoreResult<Vec<ChannelMeta>> {
        self.flush_import_batch()?;
        core_result(self.list_channels_inner(guild_id))
    }

    fn get_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> CoreResult<Option<ChannelMeta>> {
        self.flush_import_batch()?;
        core_result(self.get_channel_inner(guild_id, channel_id))
    }

    fn list_members(&self, guild_id: GuildId) -> CoreResult<Vec<MemberInfo>> {
        self.flush_import_batch()?;
        core_result(self.list_members_inner(guild_id))
    }

    fn has_departed(&self, guild_id: GuildId, author: AuthorId) -> CoreResult<bool> {
        self.flush_import_batch()?;
        core_result(self.has_departed_inner(guild_id, author))
    }

    fn author_was_member_at(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        position: SyncCursor,
    ) -> CoreResult<bool> {
        self.flush_import_batch()?;
        core_result(self.author_was_member_at_inner(guild_id, author, position))
    }

    fn permissions_at(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        channel: Option<ChannelId>,
    ) -> CoreResult<u64> {
        self.flush_import_batch()?;
        core_result(self.permissions_at_inner(guild_id, author, channel))
    }

    fn append_role_write(
        &mut self,
        guild_id: GuildId,
        write: RoleWrite,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.append_role_write_inner(guild_id, write, identity))
    }

    fn append_emoji_write(
        &mut self,
        guild_id: GuildId,
        write: EmojiWrite,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.append_emoji_write_inner(guild_id, write, identity))
    }

    fn list_emojis(&self, guild_id: GuildId) -> CoreResult<Vec<CustomEmoji>> {
        self.flush_import_batch()?;
        core_result(self.list_emojis_inner(guild_id))
    }

    fn get_emoji(&self, guild_id: GuildId, name: &str) -> CoreResult<Option<CustomEmoji>> {
        self.flush_import_batch()?;
        core_result(
            self.emoji_row_inner(guild_id, name)
                .map(|row| row.map(|row| row.into_public(guild_id, name.to_string()))),
        )
    }

    fn append_moderation(
        &mut self,
        guild_id: GuildId,
        action: ModerationAction,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.append_moderation_inner(guild_id, action, identity))
    }

    fn moderation_state(&self, guild_id: GuildId, author: AuthorId) -> CoreResult<ModerationState> {
        self.flush_import_batch()?;
        core_result(self.moderation_state_inner(guild_id, author))
    }

    fn roster_adoption(&self, guild_id: GuildId) -> CoreResult<Option<RosterAdoption>> {
        self.flush_import_batch()?;
        core_result(self.roster_adoption_inner(guild_id))
    }

    fn roster_established(&self, guild_id: GuildId) -> CoreResult<bool> {
        self.flush_import_batch()?;
        core_result(self.roster_established_inner(guild_id))
    }

    fn adopt_roster(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.adopt_roster_inner(guild_id, identity))
    }

    fn author_prev_conflict(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> CoreResult<Option<PrevConflict>> {
        self.flush_import_batch()?;
        core_result(self.author_prev_conflict_inner(guild_id, author))
    }

    fn append_member_joined(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.append_member_joined_inner(guild_id, display_name, identity))
    }

    fn append_member_joined_v2(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        admission: AdmissionProof,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.append_member_joined_v2_inner(guild_id, display_name, admission, identity))
    }

    fn admission_for_invite(
        &self,
        guild_id: GuildId,
        invite_id: [u8; ovvc_core::invite::INVITE_ID_BYTES],
    ) -> CoreResult<Option<AdmissionRecord>> {
        self.flush_import_batch()?;
        core_result(self.admission_for_invite_inner(guild_id, invite_id))
    }

    fn set_profile(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.set_profile_inner(guild_id, about, pronouns, links, avatar, identity))
    }

    fn member_profile(&self, guild_id: GuildId, author: AuthorId) -> CoreResult<MemberProfile> {
        self.flush_import_batch()?;
        core_result(self.member_profile_inner(guild_id, author))
    }

    fn indexed_direct_announcements(&self) -> CoreResult<Option<Vec<IndexedDirectAnnouncement>>> {
        self.flush_import_batch()?;
        core_result(self.dm_announcements_inner().map(Some))
    }

    fn announce_direct_message(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        peer: AuthorId,
        dm: GuildId,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.announce_direct_message_inner(guild_id, channel_id, peer, dm, identity))
    }

    fn append_friend_event(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        kind: EventKind,
        identity: &Identity,
    ) -> CoreResult<SignedEvent> {
        self.flush_import_batch()?;
        core_result(self.append_friend_event_inner(guild_id, channel_id, kind, identity))
    }

    fn set_display_name(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.set_display_name_inner(guild_id, display_name, identity))
    }

    fn leave_guild(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
    ) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.leave_guild_inner(guild_id, identity))
    }

    fn delete_guild(&mut self, guild_id: GuildId, identity: &Identity) -> CoreResult<()> {
        self.flush_import_batch()?;
        core_result(self.delete_guild_inner(guild_id, identity))
    }

    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> CoreResult<Vec<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.history_inner(guild_id, channel_id, limit))
    }

    fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> CoreResult<EventPage> {
        self.flush_import_batch()?;
        core_result(self.history_before_inner(guild_id, channel_id, cursor, limit))
    }

    fn get_event(&self, guild_id: GuildId, event_id: EventId) -> CoreResult<Option<SignedEvent>> {
        self.flush_import_batch()?;
        core_result(self.get_event_inner(guild_id, event_id))
    }

    fn put_blob(&mut self, id: AttachmentId, bytes: &[u8]) -> CoreResult<()> {
        core_result(self.put_blob_inner(id, bytes))
    }

    fn get_blob(&self, id: AttachmentId) -> CoreResult<Option<Vec<u8>>> {
        core_result(self.get_blob_inner(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::Storage;

    fn identity(seed: u8) -> Identity {
        Identity::from_seed([seed; 32])
    }

    /// A position at `lamport` before every event that shares the value, which
    /// makes positional assertions independent of the event ids an arrival
    /// order produces.
    fn before_lamport(lamport: u64) -> SyncCursor {
        SyncCursor {
            lamport,
            event_id: Some(EventId([0u8; 32])),
        }
    }

    /// Sign one link of a manual author chain. The role tests build a fresh
    /// chain per arrival order so every event still extends the previous one.
    #[allow(clippy::too_many_arguments)]
    fn chain_event(
        identity: &Identity,
        guild_id: GuildId,
        seq: u64,
        lamport: u64,
        prev: EventId,
        kind: EventKind,
    ) -> SignedEvent {
        identity
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id,
                channel_id: None,
                author: identity.author_id(),
                seq,
                lamport,
                timestamp: now_unix(),
                prev: Some(prev),
                kind,
            })
            .unwrap()
    }

    /// The base log of a guild: creation, `#general` and the founder's join.
    fn base_events(identity: &Identity) -> (ovvc_core::CreatedGuild, Vec<SignedEvent>) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let created = store.create_guild("roles", identity).unwrap();
        let events = store
            .events_after(created.guild.id, SyncCursor::start(), 100, usize::MAX)
            .unwrap()
            .events;
        (created, events)
    }

    fn import_all(store: &mut Store, events: &[SignedEvent]) {
        for event in events {
            store.import_event(event.clone()).unwrap();
        }
    }

    /// Sign one message on a manual author chain.
    fn message_event(
        identity: &Identity,
        guild_id: GuildId,
        channel_id: ChannelId,
        seq: u64,
        lamport: u64,
        prev: Option<EventId>,
        body: &str,
    ) -> SignedEvent {
        identity
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id,
                channel_id: Some(channel_id),
                author: identity.author_id(),
                seq,
                lamport,
                timestamp: now_unix(),
                prev,
                kind: EventKind::Message {
                    body: body.to_string(),
                },
            })
            .unwrap()
    }

    /// A chain of `count` messages from one non-founder author.
    fn message_chain(
        identity: &Identity,
        guild_id: GuildId,
        channel_id: ChannelId,
        start_lamport: u64,
        count: u64,
    ) -> Vec<SignedEvent> {
        let mut events = Vec::with_capacity(count as usize);
        let mut prev = None;
        for seq in 0..count {
            let event = message_event(
                identity,
                guild_id,
                channel_id,
                seq,
                start_lamport + seq,
                prev,
                &format!("message {seq}"),
            );
            prev = Some(event.id().unwrap());
            events.push(event);
        }
        events
    }

    fn message_bodies(events: &[SignedEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| event.body.kind.message_body().map(str::to_string))
            .collect()
    }

    #[test]
    fn thread_messages_do_not_leak_into_the_parent_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(231);
        let created = store.create_guild("threads", &founder).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;

        let root = store
            .post_message(guild, general, "root message", &founder)
            .unwrap();
        let (thread, _) = store
            .create_thread(guild, "follow-up", root.id().unwrap(), &founder)
            .unwrap();
        store
            .post_message(guild, thread.id, "thread reply", &founder)
            .unwrap();
        store
            .post_message(guild, general, "sibling message", &founder)
            .unwrap();

        let parent_history = store.history(guild, general, 100).unwrap();
        let parent_bodies = message_bodies(&parent_history);
        assert!(parent_bodies.contains(&"root message".to_string()));
        assert!(parent_bodies.contains(&"sibling message".to_string()));
        assert!(
            !parent_bodies.contains(&"thread reply".to_string()),
            "a thread message leaked into the parent history: {parent_bodies:?}"
        );

        let thread_history = store.history(guild, thread.id, 100).unwrap();
        let thread_bodies = message_bodies(&thread_history);
        assert!(thread_bodies.contains(&"thread reply".to_string()));
        assert!(
            !thread_bodies.contains(&"root message".to_string())
                && !thread_bodies.contains(&"sibling message".to_string()),
            "a parent message leaked into the thread history: {thread_bodies:?}"
        );

        for threads in [
            store.list_threads(guild, Some(general), None).unwrap(),
            store
                .list_threads(guild, None, Some(root.id().unwrap()))
                .unwrap(),
            store
                .list_threads(guild, Some(general), Some(root.id().unwrap()))
                .unwrap(),
        ] {
            assert_eq!(threads.len(), 1);
            assert_eq!(threads[0].channel.id, thread.id);
            assert_eq!(threads[0].channel.kind, ChannelKind::Thread);
            assert_eq!(threads[0].parent_channel, general);
            assert_eq!(threads[0].parent_message, root.id().unwrap());
        }
    }

    #[test]
    fn a_thread_cannot_be_opened_under_another_thread() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(232);
        let created = store.create_guild("nested", &founder).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;

        let root = store
            .post_message(guild, general, "root", &founder)
            .unwrap();
        let (thread, _) = store
            .create_thread(guild, "first", root.id().unwrap(), &founder)
            .unwrap();
        let inside = store
            .post_message(guild, thread.id, "inside", &founder)
            .unwrap();
        let error = store
            .create_thread(guild, "second", inside.id().unwrap(), &founder)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("nested threads are not allowed"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn a_thread_cannot_be_opened_on_a_voice_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(233);
        let created = store.create_guild("voice", &founder).unwrap();
        let guild = created.guild.id;
        let (voice, _) = store
            .create_channel_in(guild, "stage", ChannelKind::Voice, None, &founder)
            .unwrap();
        let message = store
            .post_message(guild, voice.id, "hello", &founder)
            .unwrap();
        let error = store
            .create_thread(guild, "topic", message.id().unwrap(), &founder)
            .unwrap_err()
            .to_string();
        assert!(error.contains("text channel"), "unexpected error: {error}");
    }

    #[test]
    fn a_thread_needs_a_message_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(234);
        let created = store.create_guild("missing", &founder).unwrap();
        let guild = created.guild.id;
        let error = store
            .create_thread(guild, "topic", EventId([9u8; 32]), &founder)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("parent message"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn opening_a_thread_needs_create_threads_but_the_founder_is_exempt() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(235);
        let member = identity(236);
        let created = store.create_guild("permissions", &founder).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;

        store
            .append_member_joined(guild, "bob", &member)
            .unwrap()
            .expect("a new member joins");

        // Remove only CREATE_THREADS from @everyone; the member keeps the send
        // bit, so they can post the message a thread would hang from.
        let everyone = everyone_role_id(guild);
        store
            .append_new_event(
                guild,
                None,
                EventKind::RoleUpdated {
                    role_id: everyone,
                    name: "everyone".to_string(),
                    colour: 0,
                    position: 0,
                    permissions: DEFAULT_EVERYONE & !Permission::CREATE_THREADS,
                    hoist: false,
                },
                &founder,
            )
            .unwrap();

        let root = store
            .post_message(guild, general, "member root", &member)
            .unwrap();
        let error = store
            .create_thread(guild, "denied", root.id().unwrap(), &member)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("permission denied: create threads"),
            "unexpected error: {error}"
        );

        // Restore the guild-wide bit and deny it on the parent channel
        // instead. A thread inherits the parent channel's overrides, so the
        // member is still refused even though `@everyone` allows the bit.
        store
            .append_new_event(
                guild,
                None,
                EventKind::RoleUpdated {
                    role_id: everyone,
                    name: "everyone".to_string(),
                    colour: 0,
                    position: 0,
                    permissions: DEFAULT_EVERYONE,
                    hoist: false,
                },
                &founder,
            )
            .unwrap();
        store
            .append_new_event(
                guild,
                None,
                EventKind::ChannelOverrideSet {
                    role_id: everyone,
                    target: general,
                    allow: 0,
                    deny: Permission::CREATE_THREADS,
                },
                &founder,
            )
            .unwrap();
        let error = store
            .create_thread(guild, "denied-again", root.id().unwrap(), &member)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("permission denied: create threads"),
            "unexpected error: {error}"
        );

        // The founder floor is absolute (§4.3), so the same write succeeds.
        store
            .create_thread(guild, "allowed", root.id().unwrap(), &founder)
            .unwrap();
    }

    /// A page commit is one fsync and one guild+meta transaction pair per
    /// bounded chunk, not three fsyncs per event.
    #[test]
    fn a_page_of_content_imports_commits_once_per_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(201);
        let author = identity(202);
        let created = store.create_guild("batched", &founder).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;

        let commits_before = store.import_commits.load(Ordering::SeqCst);
        let syncs_before = store.syncs.load(Ordering::SeqCst);

        // Exactly two full chunks: two log fsyncs and two transaction pairs.
        let events = message_chain(&author, guild, channel, 100, 1000);
        for event in &events {
            assert!(store.import_event(event.clone()).unwrap());
        }

        assert_eq!(
            store.import_commits.load(Ordering::SeqCst) - commits_before,
            2,
            "1000 events in 500-event chunks must commit two transaction pairs"
        );
        assert_eq!(
            store.syncs.load(Ordering::SeqCst) - syncs_before,
            2,
            "one log fsync per chunk"
        );

        // Every event is readable through the normal range path after the last
        // chunk committed.
        // The page also holds the three guild-creation events.
        let page = store
            .events_after(guild, SyncCursor::start(), 2000, usize::MAX)
            .unwrap();
        assert_eq!(page.events.len(), 1003);
    }

    /// The tail of a page flushes when the next operation needs the index: a
    /// read, a local write, or a structural event.
    #[test]
    fn a_partial_page_is_settled_by_the_next_operation() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(203);
        let author = identity(204);
        let created = store.create_guild("partial", &founder).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;

        let commits_before = store.import_commits.load(Ordering::SeqCst);
        let events = message_chain(&author, guild, channel, 100, 123);
        for event in &events {
            assert!(store.import_event(event.clone()).unwrap());
        }
        assert_eq!(
            store.import_commits.load(Ordering::SeqCst),
            commits_before,
            "a partial page waits for a boundary"
        );

        // A read is a boundary: it settles the batch before answering.
        assert_eq!(
            store
                .events_after(guild, SyncCursor::start(), 1000, usize::MAX)
                .unwrap()
                .events
                .len(),
            3 + 123
        );
        assert_eq!(
            store.import_commits.load(Ordering::SeqCst) - commits_before,
            1
        );
    }

    /// A refused event does not drop the valid events around it.
    #[test]
    fn a_refused_event_inside_a_page_leaves_the_rest_intact() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(205);
        let author = identity(206);
        let created = store.create_guild("refusal", &founder).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;

        let first = message_event(&author, guild, channel, 0, 10, None, "kept");
        let first_id = first.id().unwrap();
        // An empty body is refused by the message rule. It still names `first`
        // as its predecessor, so the third event continues from `first`.
        let refused = message_event(&author, guild, channel, 1, 11, Some(first_id), "");
        let last = message_event(&author, guild, channel, 2, 12, Some(first_id), "also kept");

        assert!(store.import_event(first.clone()).unwrap());
        assert!(store.import_event(refused).is_err());
        assert!(store.import_event(last.clone()).unwrap());

        assert!(store.has_event(first_id).unwrap());
        assert!(store.has_event(last.id().unwrap()).unwrap());
        assert_eq!(
            store
                .events_after(guild, SyncCursor::start(), 100, usize::MAX)
                .unwrap()
                .events
                .len(),
            3 + 2
        );
    }

    /// The exact window between the log fsync and the index commit: the batch
    /// is abandoned as a SIGKILL would, then reopening replays only that suffix
    /// and a second open replays nothing.
    #[test]
    fn a_crash_after_the_log_sync_replays_only_the_unindexed_page_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(207);
        let author = identity(208);
        let created = store.create_guild("crash", &founder).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;

        // 500 events fill one chunk, which is the batch that "crashes".
        let events = message_chain(&author, guild, channel, 100, IMPORT_BATCH_EVENTS as u64);
        store
            .crash_before_index_commit
            .store(true, Ordering::SeqCst);
        for event in &events {
            store.import_event(event.clone()).unwrap();
        }
        // The batch was fsynced and dropped; the in-memory batch is gone, so
        // closing the store (which settles only an open batch) behaves like a
        // killed process that never got its destructor.
        // The marker must exist before the reopen, or the test would be
        // measuring the wrong thing.
        {
            let db = store.guild_db(guild).unwrap();
            let txn = db.begin_read().unwrap();
            let marker = txn
                .open_table(DERIVED_INDEX)
                .unwrap()
                .get(guild.as_bytes().as_slice())
                .unwrap()
                .is_some();
            assert!(marker, "creation did not write the derived-index marker");
        }
        drop(store);

        let reopened = Store::open(dir.path()).unwrap();
        assert_eq!(
            reopened.recovery_indexed.load(Ordering::SeqCst),
            events.len(),
            "recovery must replay exactly the unindexed page"
        );
        for event in &events {
            assert!(reopened.has_event(event.id().unwrap()).unwrap());
        }
        assert_eq!(
            reopened
                .events_after(guild, SyncCursor::start(), 1000, usize::MAX)
                .unwrap()
                .events
                .len(),
            3 + events.len()
        );

        // A second open has nothing left to replay: the committed page advanced
        // the durable cursor.
        drop(reopened);
        let reopened_again = Store::open(dir.path()).unwrap();
        assert_eq!(reopened_again.recovery_indexed.load(Ordering::SeqCst), 0);
    }

    /// Every local role write appends the expected signed event, and the head
    /// state reflects it: a revoke removes the role from the member's
    /// effective permissions and a delete tombstones the definition.
    #[test]
    fn local_role_writes_append_events_and_change_effective_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(94);
        let member = identity(95);
        let created = store.create_guild("role writes", &founder).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;
        store
            .append_member_joined(guild, "bob", &member)
            .unwrap()
            .expect("a new member joins");

        // Create: the daemon allocates the id, so the event names it.
        let created_event = store
            .append_role_write(
                guild,
                RoleWrite::Create {
                    name: "  Moderate  ".to_string(),
                    colour: 0x0011_2233,
                    position: 3,
                    permissions: Permission::MANAGE_MESSAGES,
                },
                &founder,
            )
            .unwrap();
        assert_eq!(created_event.body.author, founder.author_id());
        let role_id = match &created_event.body.kind {
            EventKind::RoleCreated { role_id, name, .. } => {
                assert_eq!(name, "Moderate", "the write path trims the name");
                *role_id
            }
            other => panic!("expected RoleCreated, got {other:?}"),
        };
        assert_eq!(
            store
                .role_inner(guild, role_id)
                .unwrap()
                .unwrap()
                .permissions,
            Permission::MANAGE_MESSAGES
        );

        // Assign, then assert the member's effective bits include the role's.
        let assigned = store
            .append_role_write(
                guild,
                RoleWrite::Assign {
                    role_id,
                    target: member.author_id(),
                },
                &founder,
            )
            .unwrap();
        assert!(matches!(assigned.body.kind, EventKind::RoleAssigned { .. }));
        assert_ne!(
            store
                .permissions_at_inner(guild, member.author_id(), Some(general))
                .unwrap()
                & Permission::MANAGE_MESSAGES,
            0
        );

        // Revoke removes it from the member's effective permissions.
        let revoked = store
            .append_role_write(
                guild,
                RoleWrite::Revoke {
                    role_id,
                    target: member.author_id(),
                },
                &founder,
            )
            .unwrap();
        assert!(matches!(revoked.body.kind, EventKind::RoleRevoked { .. }));
        assert_eq!(
            store
                .permissions_at_inner(guild, member.author_id(), Some(general))
                .unwrap()
                & Permission::MANAGE_MESSAGES,
            0
        );

        // Assign again so an override has something to affect on the channel.
        store
            .append_role_write(
                guild,
                RoleWrite::Assign {
                    role_id,
                    target: member.author_id(),
                },
                &founder,
            )
            .unwrap();
        let override_set = store
            .append_role_write(
                guild,
                RoleWrite::OverrideSet {
                    role_id,
                    target_channel: general,
                    allow: 0,
                    deny: Permission::MANAGE_MESSAGES,
                },
                &founder,
            )
            .unwrap();
        assert!(matches!(
            override_set.body.kind,
            EventKind::ChannelOverrideSet {
                target,
                deny: Permission::MANAGE_MESSAGES,
                ..
            } if target == general
        ));
        assert_eq!(
            store
                .permissions_at_inner(guild, member.author_id(), Some(general))
                .unwrap()
                & Permission::MANAGE_MESSAGES,
            0,
            "the channel deny removes the role's bit"
        );

        let cleared = store
            .append_role_write(
                guild,
                RoleWrite::OverrideClear {
                    role_id,
                    target_channel: general,
                },
                &founder,
            )
            .unwrap();
        assert!(matches!(
            cleared.body.kind,
            EventKind::ChannelOverrideCleared { .. }
        ));
        assert_ne!(
            store
                .permissions_at_inner(guild, member.author_id(), Some(general))
                .unwrap()
                & Permission::MANAGE_MESSAGES,
            0,
            "clearing the deny restores the role's bit"
        );

        // Update rewrites the definition.
        let updated = store
            .append_role_write(
                guild,
                RoleWrite::Update {
                    role_id,
                    name: "Mods".to_string(),
                    colour: 0,
                    position: 4,
                    permissions: Permission::MANAGE_MESSAGES,
                },
                &founder,
            )
            .unwrap();
        assert!(matches!(updated.body.kind, EventKind::RoleUpdated { .. }));
        assert_eq!(
            store.role_inner(guild, role_id).unwrap().unwrap().name,
            "Mods"
        );

        // Delete tombstones the row; the still-assigned role is inert.
        let deleted = store
            .append_role_write(guild, RoleWrite::Delete { role_id }, &founder)
            .unwrap();
        assert!(matches!(deleted.body.kind, EventKind::RoleDeleted { .. }));
        assert!(store.role_inner(guild, role_id).unwrap().is_none());
        assert_eq!(store.role_count_inner(guild).unwrap(), 0);
        assert_eq!(
            store
                .permissions_at_inner(guild, member.author_id(), None)
                .unwrap()
                & Permission::MANAGE_MESSAGES,
            0,
            "a deleted role contributes no bits even while the assignment row stays"
        );
    }

    /// A role write the gate refuses writes nothing: the event count and the
    /// guild lamport are unchanged.
    #[test]
    fn a_refused_local_role_write_appends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(96);
        let created = store.create_guild("refused", &founder).unwrap();
        let guild = created.guild.id;
        let before = store
            .events_after(guild, SyncCursor::start(), 1000, usize::MAX)
            .unwrap()
            .events
            .len();
        let lamport_before = store.guild_lamport(guild).unwrap();

        let error = store
            .append_role_write(
                guild,
                RoleWrite::Create {
                    // An undefined bit (19 is above the known mask) is a
                    // structural refusal.
                    name: "Bad".to_string(),
                    colour: 0,
                    position: 1,
                    permissions: 1 << 19,
                },
                &founder,
            )
            .expect_err("an unknown permission bit is refused");
        assert!(
            error.to_string().contains("does not define"),
            "unexpected error: {error}"
        );
        assert_eq!(
            store
                .events_after(guild, SyncCursor::start(), 1000, usize::MAX)
                .unwrap()
                .events
                .len(),
            before
        );
        assert_eq!(store.guild_lamport(guild).unwrap(), lamport_before);
    }

    /// The role cap is sized to this project (Q9b): the 65th role is refused
    /// with the existing stable string.
    #[test]
    fn the_sixty_fifth_role_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(97);
        let created = store.create_guild("capped roles", &founder).unwrap();
        let guild = created.guild.id;

        for index in 0..MAX_ROLES_PER_GUILD {
            store
                .append_role_write(
                    guild,
                    RoleWrite::Create {
                        name: format!("role-{index}"),
                        colour: 0,
                        position: (index + 1) as u32,
                        permissions: 0,
                    },
                    &founder,
                )
                .unwrap_or_else(|error| panic!("role {index} was refused: {error}"));
        }
        assert_eq!(store.role_count_inner(guild).unwrap(), MAX_ROLES_PER_GUILD);

        let error = store
            .append_role_write(
                guild,
                RoleWrite::Create {
                    name: "one too many".to_string(),
                    colour: 0,
                    position: 999,
                    permissions: 0,
                },
                &founder,
            )
            .expect_err("the 65th role must be refused");
        assert!(
            error.to_string().contains("role limit reached"),
            "unexpected error: {error}"
        );
        assert!(error.to_string().contains("64"), "the cap is 64: {error}");
        assert_eq!(store.role_count_inner(guild).unwrap(), MAX_ROLES_PER_GUILD);
    }

    /// The override cap is per target (Q9b): the 33rd override on one channel
    /// is refused, but updating one of the existing 32 is still allowed.
    #[test]
    fn the_thirty_third_override_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(98);
        let created = store.create_guild("capped overrides", &founder).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;

        let mut role_ids = Vec::new();
        for index in 0..MAX_OVERRIDES_PER_TARGET + 1 {
            let event = store
                .append_role_write(
                    guild,
                    RoleWrite::Create {
                        name: format!("override-role-{index}"),
                        colour: 0,
                        position: (index + 1) as u32,
                        permissions: 0,
                    },
                    &founder,
                )
                .unwrap();
            match event.body.kind {
                EventKind::RoleCreated { role_id, .. } => role_ids.push(role_id),
                other => panic!("expected RoleCreated, got {other:?}"),
            }
        }

        for (index, role_id) in role_ids.iter().take(MAX_OVERRIDES_PER_TARGET).enumerate() {
            store
                .append_role_write(
                    guild,
                    RoleWrite::OverrideSet {
                        role_id: *role_id,
                        target_channel: general,
                        allow: Permission::VIEW_CHANNEL,
                        deny: 0,
                    },
                    &founder,
                )
                .unwrap_or_else(|error| panic!("override {index} was refused: {error}"));
        }
        assert_eq!(
            store.role_overrides_inner(guild, general).unwrap().len(),
            MAX_OVERRIDES_PER_TARGET
        );

        let error = store
            .append_role_write(
                guild,
                RoleWrite::OverrideSet {
                    role_id: role_ids[MAX_OVERRIDES_PER_TARGET],
                    target_channel: general,
                    allow: Permission::VIEW_CHANNEL,
                    deny: 0,
                },
                &founder,
            )
            .expect_err("the 33rd override must be refused");
        assert!(
            error.to_string().contains("override limit reached"),
            "unexpected error: {error}"
        );
        assert!(error.to_string().contains("32"), "the cap is 32: {error}");

        // Updating an existing row is not a new row and stays allowed.
        store
            .append_role_write(
                guild,
                RoleWrite::OverrideSet {
                    role_id: role_ids[0],
                    target_channel: general,
                    allow: Permission::VIEW_CHANNEL,
                    deny: Permission::SEND_MESSAGES,
                },
                &founder,
            )
            .expect("an update to an existing override is allowed at the cap");
    }

    /// Q6b: there is no `OwnershipTransferred` writer in v1. A new event is
    /// refused on both gates, but one already in a log replays and decodes.
    #[test]
    fn ownership_transfer_is_refused_when_new_but_replays() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = identity(99);
        let bob = identity(100);
        let created = store.create_guild("ownership", &alice).unwrap();
        let guild = created.guild.id;
        store.append_member_joined(guild, "bob", &bob).unwrap();

        let alice_head = store
            .events_after(guild, SyncCursor::start(), 1000, usize::MAX)
            .unwrap()
            .events
            .into_iter()
            .rfind(|event| event.body.author == alice.author_id())
            .expect("alice has a creation event");
        let transfer = alice
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: guild,
                channel_id: None,
                author: alice.author_id(),
                seq: alice_head.body.seq + 1,
                lamport: store.guild_lamport(guild).unwrap() + 1,
                timestamp: now_unix(),
                prev: Some(alice_head.id().unwrap()),
                kind: EventKind::OwnershipTransferred {
                    target: bob.author_id(),
                },
            })
            .unwrap();

        let error = store
            .import_event(transfer.clone())
            .expect_err("a new ownership transfer is not in this release");
        assert!(
            error.to_string().contains("not in this release"),
            "unexpected error: {error}"
        );

        // The local gate refuses it too, even when the founder signs it.
        let local_error = store
            .append_new_event(
                guild,
                None,
                EventKind::OwnershipTransferred {
                    target: bob.author_id(),
                },
                &alice,
            )
            .expect_err("the local writer must not mint one");
        assert!(
            local_error.to_string().contains("not in this release"),
            "unexpected error: {local_error}"
        );

        // Simulate a log written before the rule existed, then replay it. The
        // tag still decodes and the guild row still folds.
        store.append_signed_event(transfer.clone()).unwrap();
        assert!(
            !store
                .import_event(transfer.clone())
                .expect("a stored event replays idempotently"),
            "a stored event must not import twice"
        );
        let decoded = store
            .get_event(guild, transfer.id().unwrap())
            .unwrap()
            .expect("the replayed event is still stored");
        assert!(matches!(
            decoded.body.kind,
            EventKind::OwnershipTransferred { target } if target == bob.author_id()
        ));
        assert_eq!(
            store.get_guild(guild).unwrap().unwrap().founder,
            bob.author_id()
        );
    }

    /// The channel range returns only the named channel's events and a cursor
    /// continues inside that channel's key space.
    #[test]
    fn channel_range_returns_only_that_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = identity(101);
        let created = store.create_guild("channel range", &alice).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;
        let (secret, _) = store
            .create_channel_in(guild, "secret", ChannelKind::Text, None, &alice)
            .unwrap();
        let secret = secret.id;

        store
            .post_message(guild, general, "visible general", &alice)
            .unwrap();
        store
            .post_message(guild, secret, "hidden secret", &alice)
            .unwrap();
        store
            .post_message(guild, general, "visible again", &alice)
            .unwrap();

        let page = store
            .channel_events_after(guild, general, SyncCursor::start(), 500, 8 * 1024 * 1024)
            .unwrap();
        assert!(!page.events.is_empty());
        assert!(
            page.events
                .iter()
                .all(|event| event.body.channel_id == Some(general)),
            "a channel page leaked another channel: {:?}",
            page.events
                .iter()
                .map(|event| (event.body.channel_id, event.body.kind.clone()))
                .collect::<Vec<_>>()
        );
        assert!(
            page.events
                .iter()
                .any(|event| { event.body.kind.message_body() == Some("visible general") })
        );

        let last = page.events.last().unwrap();
        let cursor = SyncCursor::after(last).unwrap();
        let after = store
            .channel_events_after(guild, general, cursor, 500, 8 * 1024 * 1024)
            .unwrap();
        assert!(
            after
                .events
                .iter()
                .all(|event| event.body.channel_id == Some(general))
        );
        assert!(
            after.events.is_empty(),
            "the cursor was the last general event, so nothing follows it"
        );
    }

    /// Blob scope: an attachment only announced in a hidden channel is not
    /// visible; the same hash announced in a visible channel becomes visible.
    #[test]
    fn attachment_visibility_follows_visible_channels() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = identity(102);
        let bob = identity(103);
        let created = store.create_guild("blob scope", &alice).unwrap();
        let guild = created.guild.id;
        let general = created.general.id;
        let (secret, _) = store
            .create_channel_in(guild, "secret", ChannelKind::Text, None, &alice)
            .unwrap();
        let secret = secret.id;
        store.append_member_joined(guild, "bob", &bob).unwrap();
        store.adopt_roster(guild, &alice).unwrap();

        // Hide #secret from @everyone; the founder stays at u64::MAX.
        store
            .append_role_write(
                guild,
                RoleWrite::OverrideSet {
                    role_id: everyone_role_id(guild),
                    target_channel: secret,
                    allow: 0,
                    deny: Permission::VIEW_CHANNEL,
                },
                &alice,
            )
            .unwrap();
        assert_eq!(
            store
                .permissions_at(guild, bob.author_id(), Some(secret))
                .unwrap()
                & Permission::VIEW_CHANNEL,
            0
        );

        let bytes = b"attachment bytes".to_vec();
        let hash = hash_bytes(&bytes);
        store.put_blob(hash, &bytes).unwrap();
        let attachment = Attachment {
            hash,
            size: bytes.len() as u64,
            mime: "text/plain".to_string(),
            name: "note.txt".to_string(),
        };
        store
            .post_message_rich(
                guild,
                secret,
                "hidden file",
                None,
                &[],
                std::slice::from_ref(&attachment),
                &alice,
            )
            .unwrap();

        assert!(
            !store
                .attachment_visible_to(guild, bob.author_id(), hash)
                .unwrap(),
            "bob cannot view #secret, so the file must be refused"
        );
        assert!(
            store
                .attachment_visible_to(guild, alice.author_id(), hash)
                .unwrap(),
            "the founder can view #secret"
        );

        // Announcing the same hash in the visible channel makes it fetchable.
        store
            .post_message_rich(
                guild,
                general,
                "shared file",
                None,
                &[],
                &[attachment],
                &alice,
            )
            .unwrap();
        assert!(
            store
                .attachment_visible_to(guild, bob.author_id(), hash)
                .unwrap(),
            "a visible reference keeps the blob fetchable"
        );
    }

    /// The same role events delivered in three arrival orders leave the same
    /// role, assignment, override and history state.
    #[test]
    fn role_events_converge_regardless_of_arrival_order() {
        let alice = identity(81);
        let bob = identity(82);
        let (created, base) = base_events(&alice);
        let guild = created.guild.id;
        let general = created.general.id;
        let role_a = RoleId([90u8; 16]);
        let role_b = RoleId([91u8; 16]);

        // Tag order is arrival order, never meaning: the logical order is the
        // `lamport`, which is what `claim_metadata` compares.
        let logical: Vec<(u64, EventKind)> = vec![
            (
                10,
                EventKind::RoleCreated {
                    role_id: role_a,
                    name: "Mods".to_string(),
                    colour: 0x0011_2233,
                    position: 5,
                    permissions: Permission::VIEW_CHANNEL
                        | Permission::SEND_MESSAGES
                        | Permission::MANAGE_ROLES,
                    hoist: true,
                },
            ),
            (
                11,
                EventKind::RoleUpdated {
                    role_id: role_a,
                    name: "Moderators".to_string(),
                    colour: 0,
                    position: 6,
                    permissions: Permission::VIEW_CHANNEL
                        | Permission::SEND_MESSAGES
                        | Permission::MANAGE_ROLES
                        | Permission::KICK_MEMBERS,
                    hoist: false,
                },
            ),
            (
                12,
                EventKind::RoleAssigned {
                    role_id: role_a,
                    target: bob.author_id(),
                },
            ),
            (
                13,
                EventKind::RoleRevoked {
                    role_id: role_a,
                    target: bob.author_id(),
                },
            ),
            (
                14,
                EventKind::RoleCreated {
                    role_id: role_b,
                    name: "Temp".to_string(),
                    colour: 0,
                    position: 2,
                    permissions: Permission::VIEW_CHANNEL,
                    hoist: false,
                },
            ),
            (15, EventKind::RoleDeleted { role_id: role_b }),
            (
                16,
                EventKind::ChannelOverrideSet {
                    role_id: role_a,
                    target: general,
                    allow: Permission::VIEW_CHANNEL,
                    deny: Permission::SEND_MESSAGES,
                },
            ),
        ];

        let head = base.last().expect("base log is not empty");
        let start_seq = head.body.seq + 1;
        let start_prev = head.id().unwrap();
        let orders: [&[usize]; 3] = [
            &[0, 1, 2, 3, 4, 5, 6],
            &[6, 5, 4, 3, 2, 1, 0],
            &[3, 0, 6, 1, 5, 2, 4],
        ];

        let expected_permissions = Permission::VIEW_CHANNEL
            | Permission::SEND_MESSAGES
            | Permission::MANAGE_ROLES
            | Permission::KICK_MEMBERS;

        for (order_index, order) in orders.iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::open(dir.path()).unwrap();
            import_all(&mut store, &base);

            let mut prev = start_prev;
            for (seq, &index) in (start_seq..).zip(order.iter()) {
                let (lamport, kind) = logical[index].clone();
                let event = chain_event(&alice, guild, seq, lamport, prev, kind);
                prev = event.id().unwrap();
                store.import_event(event).unwrap();
            }

            let role = store
                .role_inner(guild, role_a)
                .unwrap()
                .expect("role A survives");
            assert_eq!(role.name, "Moderators", "order {order_index}");
            assert_eq!(role.position, 6, "order {order_index}");
            assert_eq!(
                role.permissions, expected_permissions,
                "order {order_index}"
            );
            assert!(store.role_inner(guild, role_b).unwrap().is_none());
            assert_eq!(store.role_count_inner(guild).unwrap(), 1);
            assert!(
                store
                    .role_ids_of_inner(guild, bob.author_id())
                    .unwrap()
                    .is_empty(),
                "order {order_index}: the revoke wins over the assign"
            );
            assert_eq!(
                store.role_overrides_inner(guild, general).unwrap(),
                vec![RoleOverride {
                    role_id: role_a,
                    target: general,
                    allow: Permission::VIEW_CHANNEL,
                    deny: Permission::SEND_MESSAGES,
                }],
                "order {order_index}"
            );

            // Positional history is order-free because it is keyed by
            // `(lamport, event_id)`, and the logical Lamports never move.
            assert!(
                store
                    .role_granted_at_inner(guild, role_a, bob.author_id(), before_lamport(13))
                    .unwrap(),
                "order {order_index}: the grant at 12 is still effective before the revoke"
            );
            assert!(
                !store
                    .role_granted_at_inner(guild, role_a, bob.author_id(), before_lamport(14))
                    .unwrap(),
                "order {order_index}: the revoke at 13 is effective afterwards"
            );
        }
    }

    /// `RoleDeleted` is a tombstone: a newer re-create with the same role id
    /// wins, and a late older update cannot resurrect the deleted definition.
    #[test]
    fn role_delete_then_recreate_converges() {
        let alice = identity(83);
        let (created, base) = base_events(&alice);
        let guild = created.guild.id;
        let role = RoleId([92u8; 16]);

        let create = |name: &str, lamport: u64| {
            (
                lamport,
                EventKind::RoleCreated {
                    role_id: role,
                    name: name.to_string(),
                    colour: 0,
                    position: 4,
                    permissions: Permission::VIEW_CHANNEL,
                    hoist: false,
                },
            )
        };
        let logical = [
            create("first", 10),
            (11, EventKind::RoleDeleted { role_id: role }),
            create("second", 12),
        ];
        let head = base.last().unwrap();
        let start_seq = head.body.seq + 1;
        let start_prev = head.id().unwrap();

        for order in [[0usize, 1, 2].as_slice(), [2usize, 1, 0].as_slice()] {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::open(dir.path()).unwrap();
            import_all(&mut store, &base);
            let mut prev = start_prev;
            for (seq, &index) in (start_seq..).zip(order.iter()) {
                let (lamport, kind) = logical[index].clone();
                let event = chain_event(&alice, guild, seq, lamport, prev, kind);
                prev = event.id().unwrap();
                store.import_event(event).unwrap();
            }
            let resolved = store
                .role_inner(guild, role)
                .unwrap()
                .expect("the re-created role exists");
            assert_eq!(resolved.name, "second", "order {order:?}");
            assert_eq!(store.role_count_inner(guild).unwrap(), 1);
        }
    }

    /// A revoke at position P does not retroactively change what an event
    /// before P was allowed to do, which is the whole point of `ROLE_HISTORY`.
    #[test]
    fn a_role_revoked_at_a_position_is_still_granted_before_it() {
        let alice = identity(84);
        let bob = identity(85);
        let (created, base) = base_events(&alice);
        let guild = created.guild.id;
        let role = RoleId([93u8; 16]);

        let head = base.last().unwrap();
        let assign = chain_event(
            &alice,
            guild,
            head.body.seq + 1,
            10,
            head.id().unwrap(),
            EventKind::RoleAssigned {
                role_id: role,
                target: bob.author_id(),
            },
        );
        let revoke = chain_event(
            &alice,
            guild,
            assign.body.seq + 1,
            20,
            assign.id().unwrap(),
            EventKind::RoleRevoked {
                role_id: role,
                target: bob.author_id(),
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        import_all(&mut store, &base);
        store.import_event(assign).unwrap();
        store.import_event(revoke).unwrap();

        // Strictly before the grant: not held.
        assert!(
            !store
                .role_granted_at_inner(guild, role, bob.author_id(), before_lamport(10))
                .unwrap()
        );
        // Between the grant and the revoke: held, including at the revoke's
        // own Lamport, because the revoke has not been applied yet.
        assert!(
            store
                .role_granted_at_inner(guild, role, bob.author_id(), before_lamport(11))
                .unwrap()
        );
        assert!(
            store
                .role_granted_at_inner(guild, role, bob.author_id(), before_lamport(20))
                .unwrap()
        );
        // After the revoke: not held.
        assert!(
            !store
                .role_granted_at_inner(guild, role, bob.author_id(), before_lamport(21))
                .unwrap()
        );
        // The head agrees with the last entry.
        assert!(
            store
                .role_ids_of_inner(guild, bob.author_id())
                .unwrap()
                .is_empty()
        );
    }

    /// A failed index commit must not leave the payload invisible or let a
    /// retry sign a second event at the same sequence.
    #[test]
    fn a_failed_index_commit_is_recovered_before_the_call_returns() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let identity = Identity::from_seed([9u8; 32]);
        let created = store.create_guild("durable", &identity).unwrap();
        let recoveries = store.recoveries.load(Ordering::SeqCst);

        store.fail_index_commit.store(true, Ordering::SeqCst);
        let event = store
            .post_message(created.guild.id, created.general.id, "durable", &identity)
            .unwrap();

        assert!(
            store.recoveries.load(Ordering::SeqCst) > recoveries,
            "the failed commit must trigger recovery immediately"
        );
        let event_id = event.id().unwrap();
        assert!(
            store.has_event(event_id).unwrap(),
            "the durable payload must be indexed before the call returns"
        );
        let events = store
            .events_after(created.guild.id, SyncCursor::start(), 100, usize::MAX)
            .unwrap()
            .events;
        assert!(events.iter().any(|stored| stored.id().unwrap() == event_id));
    }

    /// Retrying an append with an event that is already stored must reuse it,
    /// not write a second copy or advance the author's sequence.
    #[test]
    fn a_retried_append_reuses_the_stored_event() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let identity = Identity::from_seed([10u8; 32]);
        let created = store.create_guild("retry", &identity).unwrap();
        let first = store
            .post_message(created.guild.id, created.general.id, "once", &identity)
            .unwrap();

        let segment = store
            .guild_dir(created.guild.id)
            .join("events")
            .join("00000001.seg");
        let len_before = std::fs::metadata(&segment).unwrap().len();
        let count_before = store
            .events_after(created.guild.id, SyncCursor::start(), 100, usize::MAX)
            .unwrap()
            .events
            .len();

        assert!(
            !store.append_signed_event(first.clone()).unwrap(),
            "the same event id must not be appended twice"
        );
        assert_eq!(std::fs::metadata(&segment).unwrap().len(), len_before);
        assert_eq!(
            store
                .events_after(created.guild.id, SyncCursor::start(), 100, usize::MAX)
                .unwrap()
                .events
                .len(),
            count_before
        );

        // The retry did not move the author's state either, so the next write
        // follows the stored event rather than forking from a stale sequence.
        let next = store
            .post_message(created.guild.id, created.general.id, "next", &identity)
            .unwrap();
        assert_eq!(next.body.seq, first.body.seq + 1);
        assert_eq!(next.body.prev, Some(first.id().unwrap()));
    }

    /// A guild created or imported by this build carries its derived-index
    /// marker, so opening it again must not rescan the whole log. This was a
    /// real regression: the marker was only written by a replay, so every
    /// daemon start rebuilt profiles, activity and DM rows from the log.
    #[test]
    fn reopening_a_created_guild_does_not_backfill_the_derived_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(210);
        let created = store.create_guild("no backfill", &founder).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;
        for index in 0..5 {
            store
                .post_message(guild, channel, &format!("message {index}"), &founder)
                .unwrap();
        }
        // The marker must exist before the reopen, or the test would be
        // measuring the wrong thing.
        {
            let db = store.guild_db(guild).unwrap();
            let txn = db.begin_read().unwrap();
            let marker = txn
                .open_table(DERIVED_INDEX)
                .unwrap()
                .get(guild.as_bytes().as_slice())
                .unwrap()
                .is_some();
            assert!(marker, "creation did not write the derived-index marker");
        }
        drop(store);

        let reopened = Store::open(dir.path()).unwrap();
        {
            let db = reopened.guild_db(guild).unwrap();
            let txn = db.begin_read().unwrap();
            let marker = txn
                .open_table(DERIVED_INDEX)
                .unwrap()
                .get(guild.as_bytes().as_slice())
                .unwrap()
                .is_some();
            assert!(marker, "the reopen lost the derived-index marker");
        }
        assert_eq!(
            reopened.derived_backfills.load(Ordering::SeqCst),
            0,
            "reopening a created guild rescanned the log for derived indexes"
        );
        assert!(
            reopened.history(guild, channel, 10).unwrap().len() >= 5,
            "the reopen lost history"
        );
    }

    fn emoji_image(seed: u8) -> (AttachmentId, Vec<u8>) {
        let bytes = vec![b'P', b'N', b'G', seed];
        (hash_bytes(&bytes), bytes)
    }

    #[test]
    fn emoji_create_list_delete_and_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(220);
        let created = store.create_guild("emoji", &founder).unwrap();
        let guild = created.guild.id;

        let (image, bytes) = emoji_image(1);
        store.put_blob(image, &bytes).unwrap();
        let event = store
            .append_emoji_write(
                guild,
                EmojiWrite::Create {
                    name: "party".to_string(),
                    image,
                    animated: true,
                    kind: EmojiKind::Sticker,
                },
                &founder,
            )
            .unwrap();
        assert!(matches!(
            event.body.kind,
            EventKind::CustomEmojiCreated { .. }
        ));

        let list = store.list_emojis(guild).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "party");
        assert_eq!(list[0].image, image);
        assert!(list[0].animated);
        assert_eq!(list[0].kind, EmojiKind::Sticker);
        assert_eq!(
            store.get_emoji(guild, "party").unwrap().unwrap().image,
            image
        );

        // A live name is a duplicate.
        let duplicate = store
            .append_emoji_write(
                guild,
                EmojiWrite::Create {
                    name: "party".to_string(),
                    image,
                    animated: false,
                    kind: EmojiKind::Emoji,
                },
                &founder,
            )
            .unwrap_err();
        assert!(
            duplicate.to_string().contains(EMOJI_NAME_TAKEN),
            "{duplicate}"
        );

        // Deleting removes the live row.
        store
            .append_emoji_write(
                guild,
                EmojiWrite::Delete {
                    name: "party".to_string(),
                },
                &founder,
            )
            .unwrap();
        assert!(store.list_emojis(guild).unwrap().is_empty());
        assert!(store.get_emoji(guild, "party").unwrap().is_none());

        // Deleting a name that is not live is a stable not-found.
        let missing = store
            .append_emoji_write(
                guild,
                EmojiWrite::Delete {
                    name: "party".to_string(),
                },
                &founder,
            )
            .unwrap_err();
        assert!(missing.to_string().contains(EMOJI_NOT_FOUND), "{missing}");

        // A tombstoned name can be reused with a new image.
        let (image2, bytes2) = emoji_image(2);
        store.put_blob(image2, &bytes2).unwrap();
        store
            .append_emoji_write(
                guild,
                EmojiWrite::Create {
                    name: "party".to_string(),
                    image: image2,
                    animated: false,
                    kind: EmojiKind::Emoji,
                },
                &founder,
            )
            .unwrap();
        let list = store.list_emojis(guild).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].image, image2);
    }

    #[test]
    fn emoji_name_validation_is_shared_with_import() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(221);
        let created = store.create_guild("bad-emoji", &founder).unwrap();
        let guild = created.guild.id;
        let (image, bytes) = emoji_image(3);
        store.put_blob(image, &bytes).unwrap();

        for bad in ["a", "Party", "par-ty", "everyone"] {
            let error = store
                .append_emoji_write(
                    guild,
                    EmojiWrite::Create {
                        name: bad.to_string(),
                        image,
                        animated: false,
                        kind: EmojiKind::Emoji,
                    },
                    &founder,
                )
                .unwrap_err();
            assert!(error.to_string().contains("emoji name"), "{bad}: {error}");
        }
    }

    #[test]
    fn emoji_create_and_delete_converge_regardless_of_arrival_order() {
        // Build the base log and a founder-authored create on a source store.
        let source_dir = tempfile::tempdir().unwrap();
        let mut source = Store::open(source_dir.path()).unwrap();
        let founder = identity(222);
        let created = source.create_guild("converge", &founder).unwrap();
        let guild = created.guild.id;
        let member = identity(223);

        // An administrator role for the second author, so both authors are
        // allowed to write an expression and the two emoji events can arrive
        // in either order.
        let role_created = source
            .append_role_write(
                guild,
                RoleWrite::Create {
                    name: "admins".to_string(),
                    colour: 0,
                    position: 10,
                    permissions: Permission::ADMINISTRATOR,
                },
                &founder,
            )
            .unwrap();
        let role_id = match role_created.body.kind {
            EventKind::RoleCreated { role_id, .. } => role_id,
            other => panic!("expected RoleCreated, got {other:?}"),
        };
        source
            .append_role_write(
                guild,
                RoleWrite::Assign {
                    role_id,
                    target: member.author_id(),
                },
                &founder,
            )
            .unwrap();

        let base = source
            .events_after(guild, SyncCursor::start(), 100, usize::MAX)
            .unwrap()
            .events;

        let (founder_image, founder_bytes) = emoji_image(4);
        source.put_blob(founder_image, &founder_bytes).unwrap();
        let founder_event = source
            .append_emoji_write(
                guild,
                EmojiWrite::Create {
                    name: "shared".to_string(),
                    image: founder_image,
                    animated: false,
                    kind: EmojiKind::Emoji,
                },
                &founder,
            )
            .unwrap();

        // The second author races the same name at a higher Lamport. It is a
        // first event for that author, so it has no predecessor.
        let (member_image, _member_bytes) = emoji_image(5);
        let member_event = member
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: guild,
                channel_id: None,
                author: member.author_id(),
                seq: 0,
                lamport: founder_event.body.lamport + 1,
                timestamp: now_unix(),
                prev: None,
                kind: EventKind::CustomEmojiCreated {
                    name: "shared".to_string(),
                    image: member_image,
                    animated: false,
                    kind: EmojiKind::Emoji,
                },
            })
            .unwrap();

        let assert_order = |order: [&SignedEvent; 2]| {
            let dir = tempfile::tempdir().unwrap();
            let mut store = Store::open(dir.path()).unwrap();
            import_all(&mut store, &base);
            for event in order {
                store.import_event(event.clone()).unwrap();
            }
            let winner = store.get_emoji(guild, "shared").unwrap().unwrap();
            assert_eq!(winner.image, member_image);
            assert_eq!(winner.event_id, member_event.id().unwrap());
        };

        // Whichever arrives first, the greater `(lamport, event_id)` wins.
        assert_order([&founder_event, &member_event]);
        assert_order([&member_event, &founder_event]);
    }

    #[test]
    fn emoji_image_blob_is_content_addressed_and_size_checked() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let bytes = b"\x89PNG\r\n\x1a\nemoji".to_vec();
        let id = hash_bytes(&bytes);
        store.put_blob(id, &bytes).unwrap();
        assert_eq!(
            store.get_blob(id).unwrap().as_deref(),
            Some(bytes.as_slice())
        );

        let mismatch = store.put_blob(AttachmentId([9u8; 32]), &bytes).unwrap_err();
        assert!(mismatch.to_string().contains("hash to"), "{mismatch}");

        let oversized = vec![0u8; MAX_ATTACHMENT_BYTES as usize + 1];
        let oversized_id = hash_bytes(&oversized);
        let error = store.put_blob(oversized_id, &oversized).unwrap_err();
        assert!(error.to_string().contains("over the"), "{error}");
    }

    #[test]
    fn a_member_without_manage_expressions_cannot_create_an_emoji() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(224);
        let member = identity(225);
        let created = store.create_guild("denied-emoji", &founder).unwrap();
        let guild = created.guild.id;
        let (image, bytes) = emoji_image(6);
        store.put_blob(image, &bytes).unwrap();

        let denied = store
            .append_emoji_write(
                guild,
                EmojiWrite::Create {
                    name: "private".to_string(),
                    image,
                    animated: false,
                    kind: EmojiKind::Emoji,
                },
                &member,
            )
            .unwrap_err();
        let text = denied.to_string();
        assert!(text.contains("permission denied: manage emoji"), "{text}");
        assert!(text.contains(&guild.to_string()), "{text}");
        assert!(store.list_emojis(guild).unwrap().is_empty());
    }

    /// A friend request and its accepted response are ordinary signed events:
    /// the peer's event is visible in the same log and the two kinds round-trip
    /// through storage.
    #[test]
    fn friend_events_round_trip_between_two_authors() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = identity(230);
        let bob = identity(231);
        let created = store.create_guild("friends", &alice).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;
        store
            .append_member_joined(guild, "bob", &bob)
            .unwrap()
            .expect("bob joins");

        let request = store
            .append_friend_event(
                guild,
                channel,
                EventKind::FriendRequested {
                    peer: bob.author_id(),
                },
                &alice,
            )
            .expect("request");
        assert!(matches!(
            request.body.kind,
            EventKind::FriendRequested { peer } if peer == bob.author_id()
        ));

        // The peer answers from the same context guild.
        let response = store
            .append_friend_event(
                guild,
                channel,
                EventKind::FriendResponded {
                    peer: alice.author_id(),
                    accepted: true,
                },
                &bob,
            )
            .expect("response");
        assert!(matches!(
            response.body.kind,
            EventKind::FriendResponded {
                peer,
                accepted: true
            } if peer == alice.author_id()
        ));

        let page = store
            .events_after(guild, SyncCursor::start(), 100, usize::MAX)
            .unwrap();
        let kinds = page
            .events
            .iter()
            .map(|event| event.body.kind.clone())
            .collect::<Vec<_>>();
        assert!(kinds.iter().any(|kind| matches!(
            kind,
            EventKind::FriendRequested { peer } if *peer == bob.author_id()
        )));
        assert!(kinds.iter().any(|kind| matches!(
            kind,
            EventKind::FriendResponded {
                peer,
                accepted: true
            } if *peer == alice.author_id()
        )));

        // An unrelated kind is refused rather than signed as a friend event.
        assert!(
            store
                .append_friend_event(guild, channel, EventKind::MemberLeft, &alice)
                .is_err()
        );
        // A self relationship is refused.
        assert!(
            store
                .append_friend_event(
                    guild,
                    channel,
                    EventKind::FriendRequested {
                        peer: alice.author_id(),
                    },
                    &alice,
                )
                .is_err()
        );
    }

    #[test]
    fn a_direct_conversation_cannot_be_deleted_as_a_commune() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let me = identity(240);
        let peer = identity(241);
        let dm = direct_guild_id(&me.author_id(), &peer.author_id());
        store.create_guild_with_id(dm, "dm", "me", &me).unwrap();
        store
            .append_member_joined(dm, "peer", &peer)
            .unwrap()
            .expect("peer joins");
        assert!(store.delete_guild(dm, &me).is_err());
        assert!(store.get_guild(dm).unwrap().is_some());
    }

    #[test]
    fn deleting_a_commune_removes_the_log_shard_and_indexes_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let founder = identity(230);
        let created = store.create_guild("delete me", &founder).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;
        let message = store
            .post_message(guild, channel, "a searchable needle", &founder)
            .unwrap();
        let event_id = message.id().unwrap();
        let guild_dir = store.guild_dir(guild);
        let shard = store.shards.guild_shard_path(guild);
        assert!(guild_dir.exists());
        assert!(shard.exists());

        store.delete_guild(guild, &founder).unwrap();
        assert!(!guild_dir.exists(), "the guild log directory survived");
        assert!(!shard.exists(), "the guild index shard survived");
        assert!(store.list_guilds().unwrap().is_empty());
        assert!(store.get_guild(guild).unwrap().is_none());
        assert!(store.get_event(guild, event_id).ok().flatten().is_none());
        assert!(
            store
                .search(guild, "needle", 10)
                .unwrap_or_default()
                .is_empty()
        );
        drop(store);

        let reopened = Store::open(dir.path()).unwrap();
        assert!(reopened.list_guilds().unwrap().is_empty());
        assert!(reopened.get_guild(guild).unwrap().is_none());
        assert!(
            reopened
                .search(guild, "needle", 10)
                .unwrap_or_default()
                .is_empty()
        );
    }
}
