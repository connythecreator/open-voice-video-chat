//! The storage boundary between the domain and any concrete backend.
//!
//! Frontends and transports only ever depend on this trait, so a frontend can
//! plug in its own persistence (in-memory, browser storage, SQLite, …) without
//! touching the event model, the network layer, or the client facade.
//!
//! Implementations must uphold these invariants:
//!
//! * Every stored event is verified before it is indexed; `import_event`
//!   returns `Ok(false)` for an event that is already present.
//! * Events returned by `history`, `events_after`, and `get_event` are signed
//!   and verified; their bodies are unchanged from what the author signed.
//! * `create_guild` and friends derive sequence numbers and Lamport clocks from
//!   the stored state, never from a local wall clock alone.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::attachment::{Attachment, AttachmentId};
use crate::emoji::{CustomEmoji, EmojiWrite};
use crate::error::{CoreError, Result};
use crate::identity::Identity;
use crate::model::{
    AdmissionProof, AdmissionRecord, AuthorId, ChannelId, ChannelMeta, EventId, GuildId, GuildMeta,
    MemberInfo, PrevConflict, RosterAdoption, SearchHit, SignedEvent,
};
use crate::roles::{ModerationAction, ModerationState, RoleWrite};
use crate::timeline::{TimelineEntry, timeline};

/// A guild created together with its default `#general` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedGuild {
    pub guild: GuildMeta,
    pub general: ChannelMeta,
}

/// A position in a guild's `(lamport, event_id)` event order.
///
/// Lamport clocks are per guild and shared by every author, so ties are not an
/// edge case — they are the normal way two authors' events interleave. A bare
/// Lamport cursor therefore cannot name a page boundary; the event id breaks
/// the tie deterministically.
///
/// The default value is the position before the first event of a guild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SyncCursor {
    pub lamport: u64,
    /// `None` means "before every event at this Lamport"; otherwise only events
    /// strictly after this `(lamport, event_id)` pair are returned.
    pub event_id: Option<EventId>,
}

impl SyncCursor {
    /// The cursor that returns a guild's history from the beginning.
    pub const fn start() -> Self {
        Self {
            lamport: 0,
            event_id: None,
        }
    }

    /// The cursor immediately after `event`.
    pub fn after(event: &SignedEvent) -> Result<Self> {
        Ok(Self {
            lamport: event.body.lamport,
            event_id: Some(event.id()?),
        })
    }

    /// The cursor at `event`, used for paging backwards.
    ///
    /// This is the same `(lamport, event_id)` position as [`Self::after`]. A
    /// forward query from it returns events newer than `event`, and a
    /// backwards query returns events strictly older, so neither direction
    /// repeats the event itself.
    pub fn at(event: &SignedEvent) -> Result<Self> {
        Self::after(event)
    }

    /// True when `(lamport, event_id)` sorts strictly after this cursor.
    pub fn is_before(&self, lamport: u64, event_id: EventId) -> bool {
        match self.event_id {
            // A cursor with no event id sits before every event at its own
            // Lamport. Returning `true` for every event, as this used to do,
            // let a peer-supplied `{ lamport: N, event_id: None }` rewind a
            // sync to the beginning of the guild. `start()` is still the
            // position before the first event, because nothing sorts below
            // Lamport zero.
            None => lamport >= self.lamport,
            Some(cursor_id) => {
                lamport > self.lamport || (lamport == self.lamport && event_id > cursor_id)
            }
        }
    }

    /// True when `(lamport, event_id)` sorts strictly before this cursor. The
    /// start cursor has no preceding position, so it returns `false`.
    pub fn is_strictly_before(&self, lamport: u64, event_id: EventId) -> bool {
        match self.event_id {
            None => false,
            Some(cursor_id) => {
                lamport < self.lamport || (lamport == self.lamport && event_id < cursor_id)
            }
        }
    }
}

/// One page of a guild's event stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<SignedEvent>,
    /// Whether at least one event exists after the last returned event.
    pub more: bool,
}

/// One bounded search result, plus whether the walk stopped early.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPage {
    pub hits: Vec<SearchHit>,
    /// True when the walk ended with older events still unexamined, either
    /// because a backend scan bound was reached or because `limit` filled the
    /// page. The caller may ask for a deeper scan or treat the result as
    /// partial.
    pub more: bool,
}

/// One `DirectMessageOpened` announcement as a backend indexed it.
///
/// The store keeps the announcement rather than the client's view of it:
/// which conversation an identity sees depends on what it is asking for, so
/// the client filters these rows. [`Storage::indexed_direct_announcements`]
/// returns `None` when the backend has no index, which tells the caller to
/// scan the event log instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDirectAnnouncement {
    /// The guild whose channel carried the announcement.
    pub context: GuildId,
    /// The deterministic direct-message guild the announcement names.
    pub dm: GuildId,
    /// The announcement's author.
    pub author: AuthorId,
    /// The other member of the pair, as the announcement recorded it.
    pub peer: AuthorId,
    pub timestamp: u64,
}

/// Storage shared between the frontend, the transport, and the client facade.
///
/// A `dyn Storage` behind a mutex is the minimum shared state every layer can
/// agree on. Frontends that want to share storage across several clients (for
/// example one client per guild) construct one and pass it to each.
pub type SharedStorage = Arc<Mutex<dyn Storage>>;

/// Wrap a concrete storage backend for use across layers.
pub fn shared_storage<S: Storage + 'static>(storage: S) -> SharedStorage {
    let shared: SharedStorage = Arc::new(Mutex::new(storage));
    shared
}

/// Domain operations required from any persistence backend.
///
/// Methods taking `&mut self` may append or modify state; the rest are reads.
/// The default implementations of `find_guild` and `find_channel` are built on
/// the primitive lookups, so a backend only needs to provide those.
pub trait Storage: Send {
    // --- guild lifecycle -------------------------------------------------
    fn create_guild(&mut self, name: &str, identity: &Identity) -> Result<CreatedGuild>;

    /// Create a guild under a caller-chosen id.
    ///
    /// Direct messages need this because both sides derive the same id from
    /// their two keys with [`crate::direct_guild_id`]; a random id would give
    /// them two unrelated logs. The backend records the same creation events
    /// as [`Self::create_guild`], plus `MemberJoined` for `display_name`, and
    /// must refuse to overwrite a guild that already exists.
    fn create_guild_with_id(
        &mut self,
        guild_id: GuildId,
        name: &str,
        display_name: &str,
        identity: &Identity,
    ) -> Result<CreatedGuild> {
        let _ = (guild_id, name, display_name, identity);
        Err(CoreError::InvalidInput(
            "this storage backend cannot create a commune with a chosen id".to_string(),
        ))
    }

    fn list_guilds(&self) -> Result<Vec<GuildMeta>>;
    fn get_guild(&self, guild_id: GuildId) -> Result<Option<GuildMeta>>;

    // --- channels --------------------------------------------------------
    fn create_channel(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> Result<ChannelMeta>;

    /// `create_channel`, plus the signed event that created it when the
    /// backend records one.
    ///
    /// The client broadcasts this event so peers that are online right now
    /// learn about the new channel immediately instead of waiting for the next
    /// history sync. Backends that do not model channels as events return
    /// `None` and everything else keeps working.
    fn create_channel_with_event(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> Result<(ChannelMeta, Option<SignedEvent>)> {
        Ok((self.create_channel(guild_id, name, identity)?, None))
    }
    fn list_channels(&self, guild_id: GuildId) -> Result<Vec<ChannelMeta>>;
    fn get_channel(&self, guild_id: GuildId, channel_id: ChannelId) -> Result<Option<ChannelMeta>>;

    /// Create a channel with a kind and an optional parent category.
    ///
    /// Returns the channel and the signed event when the backend records one,
    /// so the facade can broadcast it to peers that are already online.
    fn create_channel_in(
        &mut self,
        guild_id: GuildId,
        name: &str,
        kind: crate::model::ChannelKind,
        parent: Option<ChannelId>,
        identity: &Identity,
    ) -> Result<(ChannelMeta, Option<SignedEvent>)> {
        if kind == crate::model::ChannelKind::Text && parent.is_none() {
            let (channel, event) = self.create_channel_with_event(guild_id, name, identity)?;
            return Ok((channel, event));
        }
        let _ = (guild_id, name, kind, parent, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support channel kinds or categories".to_string(),
        ))
    }

    /// Open a thread under `parent_message` in one text channel.
    ///
    /// The backend must resolve `parent_message` to its channel and refuse a
    /// missing, non-message, nested or voice/forum parent. Returns the thread
    /// channel and the signed creation event when the backend records one, so
    /// the facade can broadcast it to peers that are already online.
    fn create_thread(
        &mut self,
        guild_id: GuildId,
        name: &str,
        parent_message: EventId,
        identity: &Identity,
    ) -> Result<(ChannelMeta, Option<SignedEvent>)> {
        let _ = (guild_id, name, parent_message, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support threads".to_string(),
        ))
    }

    /// Threads in a guild, optionally narrowed to one parent channel and one
    /// parent message, in creation order.
    fn list_threads(
        &self,
        guild_id: GuildId,
        parent_channel: Option<ChannelId>,
        parent_message: Option<EventId>,
    ) -> Result<Vec<crate::model::ThreadView>> {
        let _ = (guild_id, parent_channel, parent_message);
        Ok(Vec::new())
    }

    /// Rename a channel. Returns the signed event when the backend records one.
    fn rename_channel(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        let _ = (guild_id, channel_id, name, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support channel renaming".to_string(),
        ))
    }

    /// Move a channel into `parent`, or back to the root with `None`.
    fn move_channel(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        let _ = (guild_id, channel_id, parent, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support moving channels".to_string(),
        ))
    }

    /// Create a named category for grouping channels.
    fn create_category(
        &mut self,
        guild_id: GuildId,
        name: &str,
        identity: &Identity,
    ) -> Result<(crate::model::CategoryMeta, Option<SignedEvent>)> {
        let _ = (guild_id, name, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support categories".to_string(),
        ))
    }

    /// Every category in a guild, in name order.
    fn list_categories(&self, guild_id: GuildId) -> Result<Vec<crate::model::CategoryMeta>> {
        let _ = guild_id;
        Ok(Vec::new())
    }

    /// Channels with their kind and category resolved, in sidebar order.
    ///
    /// The default builds plain text channels from [`Self::list_channels`], so
    /// a backend that has not modelled channel metadata still works.
    fn list_channel_views(&self, guild_id: GuildId) -> Result<Vec<crate::model::ChannelView>> {
        Ok(self
            .list_channels(guild_id)?
            .into_iter()
            .map(|channel| crate::model::ChannelView {
                id: channel.id,
                guild_id: channel.guild_id,
                name: channel.name,
                created_by: channel.created_by,
                created_at: channel.created_at,
                kind: crate::model::ChannelKind::Text,
                parent: None,
            })
            .collect())
    }

    // --- messages and events --------------------------------------------
    fn post_message(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        identity: &Identity,
    ) -> Result<SignedEvent>;

    /// Append a message that replies to `reply_to` and/or mentions `mentions`.
    ///
    /// `reply_to` must name a message in `channel_id`; `mentions` holds roster
    /// ids (use [`crate::mentions::parse_mentions`] to derive them from text)
    /// and is de-duplicated. A call with neither a reply nor a mention is
    /// exactly [`Self::post_message`], and should be done through that method
    /// so the common path keeps its compact event kind.
    fn post_message_full(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        identity: &Identity,
    ) -> Result<SignedEvent> {
        self.post_message_rich(
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            &[],
            identity,
        )
    }

    /// Append a message with any combination of reply, mentions and files.
    ///
    /// This is the one method a backend implements; the two narrower posting
    /// methods route here with the fields they do not carry left empty. A call
    /// with nothing set is exactly [`Self::post_message`] and is routed there
    /// so the common case keeps its compact event kind. Attachment entries are
    /// metadata only: the bytes go to the blob store through
    /// [`Self::put_blob`] and are fetched by hash.
    ///
    /// The argument list is long on purpose: each one is a field of the signed
    /// event, and bundling them into a struct would make every backend
    /// construct and destructure it for no gain.
    #[allow(clippy::too_many_arguments)]
    fn post_message_rich(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
        identity: &Identity,
    ) -> Result<SignedEvent> {
        if reply_to.is_none() && mentions.is_empty() && attachments.is_empty() {
            return self.post_message(guild_id, channel_id, body, identity);
        }
        Err(crate::error::CoreError::InvalidInput(
            "this storage backend does not support replies or attachments".to_string(),
        ))
    }

    /// Append a signed `MessageEdited` for a message `identity` authored.
    ///
    /// The event is stored in the channel of the target message. Backends
    /// reject the edit when the target is unknown locally or was written by
    /// another author; peers that lack the target ignore the edit at render
    /// time, so ordering never has to be perfect.
    fn edit_message(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
        identity: &Identity,
    ) -> Result<SignedEvent>;

    /// Append a signed `MessageDeleted` for a message `identity` authored.
    ///
    /// Deletion is a tombstone, not an erasure: peers that already hold the
    /// body keep it on disk and only stop displaying it.
    fn delete_message(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        identity: &Identity,
    ) -> Result<SignedEvent>;

    /// Add one reaction from `identity` to a message.
    fn add_reaction(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, target, emoji, identity);
        Err(crate::error::CoreError::InvalidInput(
            "this storage backend does not support reactions".to_string(),
        ))
    }

    /// Remove one reaction that `identity` previously added.
    fn remove_reaction(
        &mut self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, target, emoji, identity);
        Err(crate::error::CoreError::InvalidInput(
            "this storage backend does not support reactions".to_string(),
        ))
    }

    /// Record that `identity` has read `channel_id` up to `event_id`.
    fn mark_read(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, channel_id, event_id, identity);
        Err(crate::error::CoreError::InvalidInput(
            "this storage backend does not support read markers".to_string(),
        ))
    }

    /// Unread message counts per channel for `author`.
    ///
    /// Backends that do not track read markers return an empty map rather than
    /// failing, because unread badges are a convenience and not a sync rule.
    fn unread_counts(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> Result<HashMap<ChannelId, usize>> {
        let _ = (guild_id, author);
        Ok(HashMap::new())
    }

    /// Search folded message bodies in one guild, newest first.
    ///
    /// The default implementation walks the guild in `(lamport, event_id)`
    /// order and folds edits, deletes, and reactions with [`timeline`], so a
    /// backend that only implements `events_after` still gets correct search.
    /// A backend with a text index can override it.
    ///
    /// The result is [`Self::search_page`] without its truncation flag; a
    /// caller that needs to know whether a bounded backend stopped early uses
    /// that method directly.
    fn search(&self, guild_id: GuildId, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        Ok(self.search_page(guild_id, query, limit)?.hits)
    }

    /// One page of [`Self::search`], plus whether the walk stopped early.
    ///
    /// `more` is true when older events were left unexamined, so results may
    /// be missing. The default implementation walks the whole guild and
    /// therefore always reports `false`; a bounded backend overrides this
    /// method.
    fn search_page(&self, guild_id: GuildId, query: &str, limit: usize) -> Result<SearchPage> {
        let query = query.trim();
        if query.is_empty() || limit == 0 {
            return Ok(SearchPage {
                hits: Vec::new(),
                more: false,
            });
        }
        let needle = query.to_lowercase();
        let mut events = Vec::new();
        let mut cursor = SyncCursor::start();
        loop {
            let page = self.events_after(guild_id, cursor, 500, 8 * 1024 * 1024)?;
            if page.events.is_empty() {
                break;
            }
            cursor = SyncCursor::after(page.events.last().expect("non-empty page"))?;
            events.extend(page.events);
            if !page.more {
                break;
            }
        }

        let folded = timeline(&events)?;
        let mut hits = Vec::new();
        for entry in folded.into_iter().rev() {
            if hits.len() == limit {
                break;
            }
            if let TimelineEntry::Message { event, body, .. } = entry
                && body.to_lowercase().contains(&needle)
            {
                hits.push(SearchHit {
                    event: event.clone(),
                    body,
                });
            }
        }
        Ok(SearchPage { hits, more: false })
    }

    /// Import a signed event received from a peer.
    ///
    /// Returns `true` when the event was new and appended, `false` when it was
    /// already present.
    fn import_event(&mut self, event: SignedEvent) -> Result<bool>;

    fn has_event(&self, event_id: EventId) -> Result<bool>;

    /// Return events strictly after `cursor`, in `(lamport, event_id)` order.
    ///
    /// At most `limit` events and roughly `max_bytes` of encoded payloads are
    /// returned; a single event larger than `max_bytes` is still returned alone
    /// so that a page always makes progress. `EventPage::more` is true only
    /// when another event exists after the last returned one — it is not a
    /// guess based on `events.len() == limit`.
    fn events_after(
        &self,
        guild_id: GuildId,
        cursor: SyncCursor,
        limit: usize,
        max_bytes: usize,
    ) -> Result<EventPage>;

    /// Return one channel's events strictly after `cursor`, in
    /// `(lamport, event_id)` order.
    ///
    /// This is the channel-scoped sync range: only events whose envelope names
    /// `channel_id` are returned, and the cursor is interpreted inside that
    /// channel. `EventPage::more` is true only when another event of the same
    /// channel exists after the page. Backends that cannot answer a channel
    /// range refuse instead of silently filtering the guild stream, so a
    /// channel sync can never widen into a guild-wide read.
    fn channel_events_after(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: SyncCursor,
        limit: usize,
        max_bytes: usize,
    ) -> Result<EventPage> {
        let _ = (guild_id, channel_id, cursor, limit, max_bytes);
        Err(CoreError::Backend(
            "this storage backend cannot read a channel range".to_string(),
        ))
    }

    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> Result<Vec<SignedEvent>>;

    /// Return up to `limit` events of one channel strictly before `cursor`,
    /// oldest first.
    ///
    /// `cursor = None` means the newest events. A `Some` cursor is usually
    /// [`SyncCursor::at`] of the oldest event already loaded, so repeated
    /// calls walk backwards without overlapping or skipping a Lamport tie.
    /// `EventPage::more` is true only when at least one older event exists.
    fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> Result<EventPage>;

    fn get_event(&self, guild_id: GuildId, event_id: EventId) -> Result<Option<SignedEvent>>;

    // --- content-addressed blobs -----------------------------------------
    //
    // Attachments are announced in messages but stored outside the event log.
    // A backend that does not persist blobs may keep the defaults, which
    // report that the feature is unavailable rather than pretending the blob
    // is absent, so a caller can tell "not downloaded yet" from "this backend
    // cannot hold it".

    /// Store bytes under the id their hash names.
    ///
    /// Implementations must reject a blob when `hash_bytes(bytes)` is not
    /// `id`, when it exceeds [`crate::MAX_ATTACHMENT_BYTES`], and must not
    /// leave a partially written blob visible.
    fn put_blob(&mut self, id: AttachmentId, bytes: &[u8]) -> Result<()> {
        let _ = (id, bytes);
        Err(CoreError::Backend(
            "this storage backend does not support blobs".to_string(),
        ))
    }

    /// Read a blob, or `None` when it has not been downloaded.
    fn get_blob(&self, id: AttachmentId) -> Result<Option<Vec<u8>>> {
        let _ = id;
        Err(CoreError::Backend(
            "this storage backend does not support blobs".to_string(),
        ))
    }

    /// Whether a blob is already local.
    fn has_blob(&self, id: AttachmentId) -> Result<bool> {
        Ok(self.get_blob(id)?.is_some())
    }

    /// Whether `viewer` may fetch `attachment` because it is referenced from a
    /// place that viewer can see.
    ///
    /// Attachments carry no channel on the wire (the bytes are keyed only by
    /// their content hash), so a backend has to derive the answer from the
    /// messages that announce the hash. The rule is: true when at least one
    /// message referencing this hash lives in a channel `viewer` can view, or
    /// when a guild-level profile references it. False otherwise. Backends
    /// that cannot scan references refuse rather than guessing, so a peer
    /// cannot fetch a hidden channel's attachment by naming its hash.
    fn attachment_visible_to(
        &self,
        guild_id: GuildId,
        viewer: AuthorId,
        attachment: AttachmentId,
    ) -> Result<bool> {
        let _ = (guild_id, viewer, attachment);
        Err(CoreError::Backend(
            "this storage backend cannot scope attachments by channel".to_string(),
        ))
    }

    fn guild_lamport(&self, guild_id: GuildId) -> Result<u64>;

    // --- members ---------------------------------------------------------
    /// Roster members come only from signed `MemberJoined` events, so there
    /// is no out-of-band add. A backend that indexes events exposes their
    /// membership; a peer cannot make someone a member by posting.
    fn list_members(&self, guild_id: GuildId) -> Result<Vec<MemberInfo>>;

    /// Whether the latest membership metadata for `author` records a leave.
    ///
    /// Backends that do not track membership metadata return `false`. Callers
    /// use this to avoid undoing a deliberate leave when a later event from
    /// the same guild arrives.
    fn has_departed(&self, guild_id: GuildId, author: AuthorId) -> Result<bool> {
        let _ = (guild_id, author);
        Ok(false)
    }

    /// The effective permission bits `author` holds in `channel`, or the
    /// guild-level bits when `channel` is `None`.
    ///
    /// This is the read side of the shared role gate: the transport asks it
    /// for `VOICE_CONNECT` and `VOICE_SPEAK` on `Control` and `Media`, which
    /// have no event to authorize. The answer is evaluated at the head,
    /// because those requests have no log position.
    ///
    /// The founder and an administrator answer `u64::MAX`, so a caller must
    /// test `bits & BIT != 0` rather than compare against a mask. A backend
    /// that cannot compute permissions refuses rather than guessing.
    fn permissions_at(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        channel: Option<ChannelId>,
    ) -> Result<u64> {
        let _ = (guild_id, author, channel);
        Err(CoreError::Backend(
            "this storage backend cannot compute permissions".to_string(),
        ))
    }

    /// Apply one role write as the local identity and return the signed event.
    ///
    /// The backend allocates the id for [`RoleWrite::Create`], validates the
    /// definition structurally and appends the event through its ordinary
    /// local write path, so the same authorization gate, rank rules,
    /// `@everyone` restrictions and unknown-bit hygiene apply as for an
    /// imported event. A refused write returns the gate's error and writes
    /// nothing. Backends that cannot append role events refuse rather than
    /// silently dropping the write.
    fn append_role_write(
        &mut self,
        guild_id: GuildId,
        write: RoleWrite,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, write, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support role writes".to_string(),
        ))
    }

    /// Apply one custom-emoji write as the local identity and return the
    /// signed event.
    ///
    /// The backend validates the name, refuses a live duplicate, and appends
    /// the event through its ordinary local write path, so the same
    /// `MANAGE_EXPRESSIONS` authorization gate applies as for an imported
    /// event. The image must already be in the blob store (the caller uploads
    /// it first); the blob itself is content-addressed and checked there.
    fn append_emoji_write(
        &mut self,
        guild_id: GuildId,
        write: EmojiWrite,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, write, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support emoji writes".to_string(),
        ))
    }

    /// Every live custom emoji and sticker in one guild, in name order.
    ///
    /// A backend that does not model emoji returns an empty list rather than
    /// failing, because an empty picker is a valid answer.
    fn list_emojis(&self, guild_id: GuildId) -> Result<Vec<CustomEmoji>> {
        let _ = guild_id;
        Ok(Vec::new())
    }

    /// One live custom emoji by name, as message rendering will look it up.
    fn get_emoji(&self, guild_id: GuildId, name: &str) -> Result<Option<CustomEmoji>> {
        let _ = (guild_id, name);
        Ok(None)
    }

    /// Apply one moderation action as the local identity and return the signed
    /// event.
    ///
    /// The backend appends the event through its ordinary local write path, so
    /// the same authorization gate, rank rules and moderation state checks
    /// apply as for an imported event. A refused action returns the gate's
    /// error and writes nothing. Backends that cannot append moderation events
    /// refuse rather than silently dropping the write.
    fn append_moderation(
        &mut self,
        guild_id: GuildId,
        action: ModerationAction,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, action, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support moderation writes".to_string(),
        ))
    }

    /// The caller-visible moderation state of `author` in `guild`.
    ///
    /// Only actions in force are returned: an expired ban or timeout is
    /// filtered out, so a frontend can render "banned until X" without also
    /// re-implementing the expiry rule. Backends that do not model moderation
    /// return [`ModerationState::default`] rather than pretending the author is
    /// restricted.
    fn moderation_state(&self, guild_id: GuildId, author: AuthorId) -> Result<ModerationState> {
        let _ = (guild_id, author);
        Ok(ModerationState::default())
    }

    /// Whether `author` was on the guild's roster at `position`.
    ///
    /// `position` names an event in the guild's `(lamport, event_id)` order and
    /// the answer is the roster strictly *before* it: the event at that
    /// position has not been applied yet. A position therefore distinguishes
    /// events that share a Lamport value, which a bare Lamport cannot. An
    /// event at the author's own `MemberJoined` position reports `false`; the
    /// next event reports `true`.
    ///
    /// Admission uses this instead of the current roster so a sync page that
    /// splits between a join and a message cannot refuse the message. A
    /// backend that cannot answer refuses the question rather than guessing.
    fn author_was_member_at(
        &self,
        guild_id: GuildId,
        author: AuthorId,
        position: SyncCursor,
    ) -> Result<bool> {
        let _ = (guild_id, author, position);
        Err(CoreError::Backend(
            "this storage backend cannot answer roster history".to_string(),
        ))
    }

    /// The roster marker a guild adopted when it moved to proof-backed
    /// admission, if one was recorded.
    ///
    /// Backends that do not model admission return `None`.
    fn roster_adoption(&self, guild_id: GuildId) -> Result<Option<RosterAdoption>> {
        let _ = guild_id;
        Ok(None)
    }

    /// Whether this guild enforces roster admission.
    ///
    /// True once the founder recorded a `RosterAdopted` marker or the log has
    /// applied a proof-backed `MemberJoinedV2`. A false answer is a legacy
    /// guild: it keeps working, but imported content is not authenticated
    /// against a roster. Backends that do not model admission report `false`
    /// rather than pretending to enforce.
    fn roster_established(&self, guild_id: GuildId) -> Result<bool> {
        let _ = guild_id;
        Ok(false)
    }

    /// Adopt the current roster as the admitted set.
    ///
    /// Only the guild's founder may record the marker. It is a signed event, so
    /// peers converge on the same admitted set; appending it twice is
    /// idempotent and yields `None` the second time. Once the marker exists the
    /// store enforces roster admission at each event's `(lamport, event_id)`
    /// position; a guild without it runs the documented legacy mode.
    fn adopt_roster(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        let _ = (guild_id, identity);
        Ok(None)
    }

    /// The last `prev`-link conflict the store refused to import from `author`.
    ///
    /// `None` means no equivocation has been observed for that author.
    fn author_prev_conflict(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> Result<Option<PrevConflict>> {
        let _ = (guild_id, author);
        Ok(None)
    }

    /// Record `identity`'s display name in a guild.
    ///
    /// When the stored name differs this appends a signed `MemberRenamed`
    /// event, so peers learn the name through the normal event path. Returns
    /// the new event, or `None` when the stored name already matches.
    fn set_display_name(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>>;

    /// Append a signed `MemberJoined` for `identity` when it is not on the
    /// roster yet.
    ///
    /// Returns the new event, or `None` when the identity is already a member.
    /// A recipient that imports a `DirectMessageOpened` uses this to put its
    /// own member row into the freshly created DM guild.
    fn append_member_joined(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        let _ = (guild_id, display_name, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support event-backed membership".to_string(),
        ))
    }

    /// Append a signed `MemberJoinedV2` carrying an admission proof.
    ///
    /// This is the proof-backed join path. Returns the new event, or `None`
    /// when the identity is already a member. The backend must check the proof
    /// binds the guild and the author before signing; the roster admission
    /// rule is a separate import policy.
    fn append_member_joined_v2(
        &mut self,
        guild_id: GuildId,
        display_name: &str,
        admission: AdmissionProof,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>> {
        let _ = (guild_id, display_name, admission, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support admission proofs".to_string(),
        ))
    }

    /// The admission a guild log recorded for `invite_id`, if any.
    ///
    /// A single-use or replay cache is `(guild_id, invite_id)` keyed, and it
    /// can be rebuilt from the log, so this is a read over `MemberJoinedV2`
    /// events rather than a new table. Backends that do not model admissions
    /// return `None`.
    fn admission_for_invite(
        &self,
        guild_id: GuildId,
        invite_id: [u8; crate::invite::INVITE_ID_BYTES],
    ) -> Result<Option<AdmissionRecord>> {
        let _ = (guild_id, invite_id);
        Ok(None)
    }

    /// Publish `identity`'s profile in a guild.
    ///
    /// Appends a signed `MemberProfileUpdated`. The display name is not part of
    /// this event: it stays on `MemberRenamed`, so a peer that predates
    /// profiles still sees renames.
    fn set_profile(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, identity, about, pronouns, links, avatar);
        Err(CoreError::InvalidInput(
            "this storage backend does not support profiles".to_string(),
        ))
    }

    /// Resolve a member's profile and derived activity.
    ///
    /// Fails with [`CoreError::NotFound`] when `author` is not on the roster.
    fn member_profile(&self, guild_id: GuildId, author: AuthorId) -> Result<crate::MemberProfile> {
        let _ = (guild_id, author);
        Err(CoreError::InvalidInput(
            "this storage backend does not support profiles".to_string(),
        ))
    }

    /// Append a signed `DirectMessageOpened` to `channel_id`.
    ///
    /// The event lives in the shared `guild_id`; `dm` is the deterministic DM
    /// guild id and `peer` the other member. The backend must reject a `dm`
    /// that is not [`crate::direct_guild_id`] of the author and `peer`.
    fn announce_direct_message(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        peer: AuthorId,
        dm: GuildId,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, channel_id, peer, dm, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support direct messages".to_string(),
        ))
    }

    /// Every stored `DirectMessageOpened` announcement, in context order.
    ///
    /// Rows are grouped by guild in [`Self::list_guilds`] order and, within a
    /// guild, in `(lamport, event_id)` order, so a caller can reproduce the
    /// log scan's "first announcement wins" rule without walking every event.
    ///
    /// `None` means this backend keeps no index; the caller must scan the
    /// event log instead. The default is `None` so a custom backend that only
    /// implements the event primitives keeps working unchanged.
    fn indexed_direct_announcements(&self) -> Result<Option<Vec<IndexedDirectAnnouncement>>> {
        Ok(None)
    }

    /// Append one signed friend event to a shared context guild.
    ///
    /// `kind` must be [`crate::EventKind::FriendRequested`] or
    /// [`crate::EventKind::FriendResponded`], and `channel_id` must belong to
    /// `guild_id`. The event is ordinary, signed and broadcast like any other
    /// write; the daemon folds it into its relationship view. A backend that
    /// does not model friends refuses rather than silently dropping the write.
    fn append_friend_event(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        kind: crate::EventKind,
        identity: &Identity,
    ) -> Result<SignedEvent> {
        let _ = (guild_id, channel_id, kind, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support friend events".to_string(),
        ))
    }

    /// Append a signed `MemberLeft` for `identity` in a guild.
    ///
    /// Returns the new event, or `None` when the identity is not currently a
    /// member. The roster row is removed locally and on every peer that
    /// imports the event.
    fn leave_guild(
        &mut self,
        guild_id: GuildId,
        identity: &Identity,
    ) -> Result<Option<SignedEvent>>;

    /// Leave if still a member, then delete this device's copy of a guild:
    /// its event log directory, index shard and metadata row.
    ///
    /// Other members keep their copies; this is not a signed delete-for-all.
    /// Backends that cannot delete refuse rather than claiming success.
    fn delete_guild(&mut self, guild_id: GuildId, identity: &Identity) -> Result<()> {
        let _ = (guild_id, identity);
        Err(CoreError::InvalidInput(
            "this storage backend does not support deleting a commune".to_string(),
        ))
    }

    // --- convenience lookups --------------------------------------------
    /// Resolve a guild by exact name, hex id, or hex id prefix.
    fn find_guild(&self, needle: &str) -> Result<GuildMeta> {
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
        choose_one(matches, "commune", needle)
    }

    /// Resolve a channel inside a guild by exact name or hex id prefix.
    fn find_channel(&self, guild_id: GuildId, needle: &str) -> Result<ChannelMeta> {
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
}

fn choose_one<T>(matches: Vec<T>, kind: &str, needle: &str) -> Result<T> {
    match matches.len() {
        0 => Err(crate::error::CoreError::NotFound(format!(
            "{kind} '{needle}'"
        ))),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => Err(crate::error::CoreError::InvalidInput(format!(
            "{kind} '{needle}' is ambiguous"
        ))),
    }
}
