//! Sharding layer over several redb files.
//!
//! The store used to keep every index table in one `index.redb`. That file is
//! now split by shard key:
//!
//! * [`ShardRouter::meta`] — `index.redb`, the meta shard. It holds the global
//!   guild directory (`GUILDS`), the global event-id directory
//!   (`EVENTS_BY_ID`) and the metadata claims for guild rows.
//! * one guild shard per commune — `shards/<guild_hex>.redb`. Channels,
//!   members, per-guild event indexes, clocks, read markers and layout live
//!   here, keyed by the same `guild_id || …` keys as before.
//! * content shards for attachments — `blobs/<nn>.redb`, chosen by the first
//!   nibble of the content hash. The blob API is guild-agnostic, so content is
//!   the only shard key available to it.
//!
//! The event segment logs are unchanged: they already lived under
//! `guilds/<guild_hex>/events`, one directory per guild. Those logs remain the
//! source of truth for everything except attachment bytes: a guild shard is an
//! index that can be rebuilt from them, while a `blobs/<nn>.redb` shard holds
//! the only copy of the files its events name. A pre-sharding `index.redb` is
//! therefore copied into the blob shards before it is moved aside, and the
//! legacy file is kept until those attachments have been verified.
//! See `docs/superpowers/specs/2026-12-11-store-sharding.md` for the design.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

use ovvc_core::attachment::{AttachmentId, hash_bytes};
use ovvc_core::error::CoreError;
use ovvc_core::model::GuildId;

use crate::error::Result;
use crate::fsutil::{create_dir_private, restrict};
use crate::log::EventLocation;

/// On-disk shard format, recorded in the meta shard so an existing
/// single-file `index.redb` can be told apart from the shard layout.
///
/// A store without the marker is a pre-sharding index. It is moved aside
/// (`index.legacy.redb`) and every shard is rebuilt from the event logs on the
/// next [`crate::Store::open`], which is safe because the logs are canonical.
pub const SHARD_FORMAT_VERSION: u32 = 1;

const FORMAT_KEY: &[u8] = b"shard_format";

/// Shard format marker. Lives in the meta shard.
pub(crate) const FORMAT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("format");
pub(crate) const GUILDS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("guilds");
/// Global event-id directory. Values are a 48-byte [`EventRef`].
pub(crate) const EVENTS_BY_ID: TableDefinition<&[u8], &[u8]> = TableDefinition::new("events_by_id");

pub(crate) const CHANNELS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("channels");
pub(crate) const MEMBERS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("members");
pub(crate) const EVENTS_BY_GUILD: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("events_by_guild");
pub(crate) const EVENTS_BY_CHANNEL: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("events_by_channel");
pub(crate) const AUTHOR_STATE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("author_state");
pub(crate) const GUILD_CLOCK: TableDefinition<&[u8], &[u8]> = TableDefinition::new("guild_clock");
/// The `(lamport, event_id)` that last won each metadata row. Guild rows claim
/// in the meta shard; channel/member/layout/category rows claim in the guild
/// shard.
pub(crate) const META_SOURCE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("meta_source");
pub(crate) const READ_STATE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("read_state");
/// Attachment bytes, keyed by the 32-byte BLAKE3 hash that names them.
pub(crate) const BLOBS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("blobs");
/// Channel categories, keyed by guild and category id.
pub(crate) const CATEGORIES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("categories");
/// A channel's kind and parent category.
pub(crate) const CHANNEL_LAYOUT: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("channel_layout");
/// A thread channel's parent message, keyed by guild and thread channel id.
///
/// The value is a 32-byte event id. It lives in its own table
/// rather than widening `ChannelLayout`, so a shard written before threads
/// existed still decodes its layout rows byte-for-byte.
pub(crate) const THREAD_PARENT: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("thread_parent");
/// How far recovery has validated a guild's log. Lives in the meta shard, so
/// losing `index.redb` forces a rebuild rather than leaving the guild shards
/// claiming an index the meta directory no longer has.
pub(crate) const RECOVERY_STATE: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("recovery_state");
/// Per-author join/leave timeline, keyed by guild, author and position. It is
/// what lets `author_was_member_at` answer "roster as of an event" without
/// walking the whole log.
pub(crate) const MEMBER_HISTORY: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("member_history");
/// The roster marker a guild adopted, keyed by guild id.
pub(crate) const ROSTER_ADOPTION: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("roster_adoption");
/// Whether a guild enforces roster admission, keyed by guild id.
///
/// The value is the first `MemberJoinedV2` event id once a proof-backed join
/// has been applied, or the literal `legacy` after a one-time scan found none.
/// It exists so `validate_import` can answer "does this guild have a roster"
/// without walking the log on every event, and so a legacy guild is scanned
/// once per upgrade rather than on every open.
pub(crate) const ROSTER_MARKER: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("roster_marker");
/// The last refused `prev` link per author, keyed by guild and author.
pub(crate) const AUTHOR_CONFLICT: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("author_conflict");
/// Role definitions, keyed by guild and role id.
pub(crate) const ROLES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("roles");
/// Custom emoji and stickers, keyed by guild and the expression name. A row is
/// only present while the name is live; a delete removes it and records a
/// tombstone in `META_SOURCE`, exactly like a role row.
pub(crate) const CUSTOM_EMOJI: TableDefinition<&[u8], &[u8]> = TableDefinition::new("custom_emoji");
/// Role assignments, keyed by guild, author and role id. The presence of a row
/// means "this author holds this role".
pub(crate) const ROLE_ASSIGN: TableDefinition<&[u8], &[u8]> = TableDefinition::new("role_assign");
/// Channel/category overrides, keyed by guild, target channel and role id.
pub(crate) const ROLE_OVERRIDE: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("role_override");
/// Per-target role grant/revoke timeline, keyed by guild, role, target author
/// and position. It is the sibling of `MEMBER_HISTORY`: it answers "did this
/// author hold this role at an event's position" without folding the log.
pub(crate) const ROLE_HISTORY: TableDefinition<&[u8], &[u8]> = TableDefinition::new("role_history");
/// Local ban rows, keyed by guild and author.
pub(crate) const BANS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("bans");
/// Timeout rows, keyed by guild and author.
pub(crate) const TIMEOUTS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("timeouts");
/// The latest profile event per author, keyed by guild and author. It is a
/// derived row: a lost shard rebuilds it from the log, and it lets
/// `member_profile` answer without folding the guild.
pub(crate) const PROFILES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("profiles");
/// Per-author derived activity, keyed by guild and author: last event
/// timestamp and the count of the author's messages that are not deleted by
/// that author. Both are log-derived, so they are rebuilt on replay.
pub(crate) const AUTHOR_ACTIVITY: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("author_activity");
/// The author of every message event, keyed by guild and event id. A delete
/// needs it to decide whether the deleter is the message's author, whether
/// the message arrived before or after the delete.
pub(crate) const MESSAGE_AUTHOR: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("message_author");
/// The latest edit per `(target, author)`, keyed by guild, target event and
/// editing author. Search folds a message from this row instead of assuming an
/// edit arrives after the message it names.
pub(crate) const MESSAGE_EDITS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("message_edits");
/// Message deletions, keyed by guild, target event and deleting author. The
/// row is written even when the target has not arrived yet, so a later message
/// is counted as deleted regardless of arrival order.
pub(crate) const MESSAGE_DELETED: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("message_deleted");
/// `DirectMessageOpened` announcements, keyed by guild, Lamport and event id.
/// This is what lets a DM list read announcements without walking every event
/// of every guild.
pub(crate) const DM_ANNOUNCEMENTS: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("dm_announcements");
/// Marker that the derived per-event tables above have been backfilled for a
/// guild. A shard written before they existed has no marker, so the first open
/// after an upgrade scans its log once to fill them.
pub(crate) const DERIVED_INDEX: TableDefinition<&[u8], &[u8]> =
    TableDefinition::new("derived_index");

/// A location in one guild's segment log, paired with the guild that owns it.
///
/// `EventLocation` values are unique only within a guild, so the global
/// `EVENTS_BY_ID` directory has to carry the guild alongside the location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EventRef {
    pub guild_id: GuildId,
    pub location: EventLocation,
}

impl EventRef {
    pub fn to_bytes(self) -> [u8; 48] {
        let mut out = [0u8; 48];
        out[..32].copy_from_slice(self.guild_id.as_bytes());
        out[32..].copy_from_slice(&self.location.to_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 48 {
            return Err(CoreError::InvalidInput(format!(
                "event reference must be 48 bytes, got {}",
                bytes.len()
            ))
            .into());
        }
        let guild_id = GuildId::from_slice(&bytes[..32])?;
        let location = EventLocation::from_bytes(&bytes[32..])?;
        Ok(Self { guild_id, location })
    }
}

/// Which redb file holds which table, and how to find it on disk.
pub(crate) struct ShardRouter {
    root: PathBuf,
    meta: Database,
    guilds: RefCell<HashMap<GuildId, Arc<Database>>>,
    blobs: RefCell<HashMap<u8, Arc<Database>>>,
}

impl ShardRouter {
    /// Open the meta shard and prepare the shard directories, migrating a
    /// pre-sharding `index.redb` out of the way.
    ///
    /// Attachment bytes are the one thing the event logs cannot reproduce: a
    /// pre-sharding index is the only copy of them. They are copied into the
    /// blob shards *before* the old file is moved aside, and a previous
    /// `index.legacy.redb` is migrated before it is replaced, so an upgrade or
    /// an interrupted upgrade cannot make an attachment unreachable.
    pub fn open(root: &Path) -> Result<Self> {
        create_dir_private(root)?;
        create_dir_private(&root.join("shards"))?;
        create_dir_private(&root.join("blobs"))?;
        let meta_path = root.join("index.redb");

        if meta_path.exists() && shard_format_of_path(&meta_path)?.is_none() {
            migrate_legacy_blobs(&meta_path, root)?;
            let legacy = root.join("index.legacy.redb");
            if legacy.exists() {
                // An earlier upgrade left a legacy index behind. Its blobs are
                // migrated before it is replaced; everything else in it is
                // rebuilt from the logs.
                migrate_legacy_blobs(&legacy, root)?;
                fs::remove_file(&legacy)?;
            }
            fs::rename(&meta_path, &legacy)?;
        }

        let (meta, created) = open_or_create(&meta_path)?;
        if created || !table_exists(&meta, GUILDS)? {
            initialize_meta(&meta)?;
        }
        stamp_format(&meta)?;

        Ok(Self {
            root: root.to_path_buf(),
            meta,
            guilds: RefCell::new(HashMap::new()),
            blobs: RefCell::new(HashMap::new()),
        })
    }

    pub fn meta(&self) -> &Database {
        &self.meta
    }

    /// Path of a guild's index shard. Stable for the life of the guild.
    pub fn guild_shard_path(&self, guild_id: GuildId) -> PathBuf {
        self.root
            .join("shards")
            .join(format!("{}.redb", guild_id.to_hex()))
    }

    /// Path of the content shard that owns `id`.
    pub fn blob_shard_path(&self, id: AttachmentId) -> PathBuf {
        let bucket = id.as_bytes()[0] >> 4;
        self.root.join("blobs").join(format!("{bucket:02x}.redb"))
    }

    /// Open (or create) the index shard for `guild_id` and return a handle.
    ///
    /// The first open initializes that shard's tables. The handle is cached for
    /// the process lifetime so repeated operations do not re-open the file.
    /// Opening an existing shard does not open its tables for writing; only a
    /// newly created file (or one whose tables are missing after an interrupted
    /// creation) pays for initialization.
    pub fn guild_db(&self, guild_id: GuildId) -> Result<Arc<Database>> {
        if let Some(db) = self.guilds.borrow().get(&guild_id) {
            return Ok(Arc::clone(db));
        }
        let path = self.guild_shard_path(guild_id);
        let (db, created) = open_or_create(&path)?;
        let db = Arc::new(db);
        // A shard written by an older release has every pre-existing table but
        // not the ones this release added. Re-running the idempotent open
        // sequence creates them instead of failing the first read that needs
        // one. `ROLES` is checked as the marker for the whole role block, so a
        // store written before roles existed is upgraded in place.
        if created
            || !table_exists(&db, EVENTS_BY_GUILD)?
            || !table_exists(&db, ROSTER_MARKER)?
            || !table_exists(&db, ROLES)?
            || !table_exists(&db, CUSTOM_EMOJI)?
            || !table_exists(&db, THREAD_PARENT)?
            || !table_exists(&db, PROFILES)?
            || !table_exists(&db, MESSAGE_EDITS)?
            || !table_exists(&db, DM_ANNOUNCEMENTS)?
        {
            initialize_guild(&db)?;
        }
        self.guilds.borrow_mut().insert(guild_id, Arc::clone(&db));
        Ok(db)
    }

    /// Open (or create) the content shard for `id` and return a handle.
    pub fn blob_db(&self, id: AttachmentId) -> Result<Arc<Database>> {
        let bucket = id.as_bytes()[0] >> 4;
        if let Some(db) = self.blobs.borrow().get(&bucket) {
            return Ok(Arc::clone(db));
        }
        let path = self.blob_shard_path(id);
        let (db, created) = open_or_create(&path)?;
        let db = Arc::new(db);
        if created || !table_exists(&db, BLOBS)? {
            initialize_blobs(&db)?;
        }
        self.blobs.borrow_mut().insert(bucket, Arc::clone(&db));
        Ok(db)
    }

    /// Whether a guild shard file already exists on disk.
    pub fn guild_shard_exists(&self, guild_id: GuildId) -> bool {
        self.guild_shard_path(guild_id).exists()
    }

    /// Every `shards/<hex>.redb` file, ignoring anything that is not a
    /// canonical guild id. Recovery uses this to drop orphan shards.
    pub fn guild_shard_files(&self) -> Result<Vec<(GuildId, PathBuf)>> {
        let dir = self.root.join("shards");
        create_dir_private(&dir)?;
        let mut shards = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(guild_id) = stem.parse::<GuildId>() else {
                continue;
            };
            // Only canonical spellings are read; a differently-cased file
            // would never be opened by `guild_shard_path`.
            if stem != guild_id.to_hex() {
                continue;
            }
            shards.push((guild_id, path));
        }
        Ok(shards)
    }

    /// Delete a guild shard that no longer has an event log.
    pub fn remove_guild_shard(&self, guild_id: GuildId) -> Result<()> {
        self.guilds.borrow_mut().remove(&guild_id);
        let path = self.guild_shard_path(guild_id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn open_or_create(path: &Path) -> Result<(Database, bool)> {
    let created = !path.exists();
    let db = if created {
        Database::create(path)?
    } else {
        Database::open(path)?
    };
    restrict(path, 0o600)?;
    Ok((db, created))
}

/// Whether a table has been created in this database.
fn table_exists(db: &Database, table: TableDefinition<&[u8], &[u8]>) -> Result<bool> {
    let txn = db.begin_read()?;
    match txn.open_table(table) {
        Ok(_) => Ok(true),
        Err(redb::TableError::TableDoesNotExist(_)) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn shard_format_of_path(path: &Path) -> Result<Option<u32>> {
    let db = Database::open(path)?;
    shard_format(&db)
}

/// Copy every attachment out of a pre-sharding index into the blob shards.
///
/// Attachments are the only data the event logs cannot rebuild: an event names
/// a blob by hash, and the bytes live nowhere else. A legacy index is therefore
/// primary storage for them until the copy has been made, which is why the file
/// is only moved aside after this succeeds.
fn migrate_legacy_blobs(legacy_path: &Path, root: &Path) -> Result<()> {
    let db = Database::open(legacy_path)?;
    let txn = db.begin_read()?;
    let table = match txn.open_table(BLOBS) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
        Err(error) => return Err(error.into()),
    };

    let mut shards: HashMap<u8, Database> = HashMap::new();
    let mut copied = 0usize;
    for item in table.iter()? {
        let (key, value) = item?;
        let id = AttachmentId::from_slice(key.value())?;
        let bytes = value.value();
        if hash_bytes(bytes) != id {
            return Err(CoreError::CorruptLog {
                path: legacy_path.to_path_buf(),
                reason: format!("legacy blob {} does not hash to its key", id.short()),
            }
            .into());
        }
        let bucket = id.as_bytes()[0] >> 4;
        let shard = match shards.entry(bucket) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let path = root.join("blobs").join(format!("{bucket:02x}.redb"));
                let (shard, created) = open_or_create(&path)?;
                if created || !table_exists(&shard, BLOBS)? {
                    initialize_blobs(&shard)?;
                }
                entry.insert(shard)
            }
        };
        let write = shard.begin_write()?;
        {
            let mut table = write.open_table(BLOBS)?;
            table.insert(id.as_bytes().as_slice(), bytes)?;
        }
        write.commit()?;
        copied += 1;
    }
    drop(table);
    drop(txn);
    if copied > 0 {
        eprintln!(
            "ovvc-store: copied {copied} attachments out of {} into the blob shards",
            legacy_path.display()
        );
    }
    Ok(())
}

fn shard_format(db: &Database) -> Result<Option<u32>> {
    let txn = db.begin_read()?;
    let table = match txn.open_table(FORMAT) {
        Ok(table) => table,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let Some(value) = table.get(FORMAT_KEY)? else {
        return Ok(None);
    };
    let bytes = value.value();
    if bytes.len() != 4 {
        return Ok(None);
    }
    let version = u32::from_le_bytes(bytes.try_into().expect("length checked"));
    Ok(Some(version))
}

fn stamp_format(db: &Database) -> Result<()> {
    if shard_format(db)?.is_some() {
        return Ok(());
    }
    let txn = db.begin_write()?;
    {
        let mut table = txn.open_table(FORMAT)?;
        table.insert(FORMAT_KEY, SHARD_FORMAT_VERSION.to_le_bytes().as_slice())?;
    }
    txn.commit()?;
    Ok(())
}

fn initialize_meta(db: &Database) -> Result<()> {
    let txn = db.begin_write()?;
    txn.open_table(FORMAT)?;
    txn.open_table(GUILDS)?;
    txn.open_table(EVENTS_BY_ID)?;
    txn.open_table(META_SOURCE)?;
    txn.open_table(RECOVERY_STATE)?;
    txn.commit()?;
    Ok(())
}

fn initialize_guild(db: &Database) -> Result<()> {
    let txn = db.begin_write()?;
    txn.open_table(CHANNELS)?;
    txn.open_table(MEMBERS)?;
    txn.open_table(EVENTS_BY_GUILD)?;
    txn.open_table(EVENTS_BY_CHANNEL)?;
    txn.open_table(AUTHOR_STATE)?;
    txn.open_table(GUILD_CLOCK)?;
    txn.open_table(META_SOURCE)?;
    txn.open_table(READ_STATE)?;
    txn.open_table(CATEGORIES)?;
    txn.open_table(CHANNEL_LAYOUT)?;
    txn.open_table(THREAD_PARENT)?;
    txn.open_table(MEMBER_HISTORY)?;
    txn.open_table(ROSTER_ADOPTION)?;
    txn.open_table(ROSTER_MARKER)?;
    txn.open_table(AUTHOR_CONFLICT)?;
    txn.open_table(ROLES)?;
    txn.open_table(ROLE_ASSIGN)?;
    txn.open_table(ROLE_OVERRIDE)?;
    txn.open_table(ROLE_HISTORY)?;
    txn.open_table(CUSTOM_EMOJI)?;
    txn.open_table(BANS)?;
    txn.open_table(TIMEOUTS)?;
    txn.open_table(PROFILES)?;
    txn.open_table(AUTHOR_ACTIVITY)?;
    txn.open_table(MESSAGE_AUTHOR)?;
    txn.open_table(MESSAGE_EDITS)?;
    txn.open_table(MESSAGE_DELETED)?;
    txn.open_table(DM_ANNOUNCEMENTS)?;
    txn.open_table(DERIVED_INDEX)?;
    txn.commit()?;
    Ok(())
}

fn initialize_blobs(db: &Database) -> Result<()> {
    let txn = db.begin_write()?;
    txn.open_table(BLOBS)?;
    txn.commit()?;
    Ok(())
}
