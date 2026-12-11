//! Ordered events, opaque cursors and one pagination shape.
//!
//! The durable order is the guild log's `(lamport, event_id)`, not arrival
//! order. A page the SDK returns is always newest first; the cursor it hands
//! back names the oldest event in the page, so passing it to
//! [`crate::Sdk::history_back`] continues strictly backwards without repeating
//! or skipping an event.

use ovvc_core::{AuthorId, ChannelId, EventBody, EventId, GuildId, SignedEvent, SyncCursor};

use crate::error::{Error, Result};

/// An opaque position in a channel's log.
///
/// The wrapper is deliberate: the underlying [`SyncCursor`] is a durable
/// `(lamport, event_id)` pair, but a caller only needs to round-trip the value
/// it was given. The cursor is scoped to the channel that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor(SyncCursor);

impl Cursor {
    pub(crate) fn from_sync(cursor: SyncCursor) -> Self {
        Self(cursor)
    }

    pub(crate) fn to_sync(&self) -> SyncCursor {
        self.0
    }

    /// The Lamport component of the position.
    ///
    /// The cursor is still meant to be round-tripped rather than constructed;
    /// this and [`Self::event_id`] are for diagnostics and for matching a
    /// watermark against an event a caller already holds.
    pub fn lamport(&self) -> u64 {
        self.0.lamport
    }

    /// The event id that breaks a Lamport tie, when the cursor names one.
    pub fn event_id(&self) -> Option<EventId> {
        self.0.event_id
    }
}

/// One durable event together with the position it occupies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// The guild whose log holds this event.
    pub guild_id: GuildId,
    /// The opaque position immediately at this event.
    pub cursor: Cursor,
    /// The signed event itself.
    pub signed: SignedEvent,
}

impl Event {
    /// Wrap a signed event and derive its cursor.
    pub fn new(guild_id: GuildId, signed: SignedEvent) -> Result<Self> {
        let cursor = SyncCursor::at(&signed).map_err(Error::from)?;
        Ok(Self {
            guild_id,
            cursor: Cursor::from_sync(cursor),
            signed,
        })
    }

    /// The content-addressed event id.
    pub fn id(&self) -> Result<EventId> {
        self.signed.id().map_err(Error::from)
    }

    /// The author that signed the event.
    pub fn author(&self) -> AuthorId {
        self.signed.body.author
    }

    /// The channel the event belongs to, when it is channel-scoped.
    pub fn channel_id(&self) -> Option<ChannelId> {
        self.signed.body.channel_id
    }

    /// The Lamport clock; the first half of the canonical order.
    pub fn lamport(&self) -> u64 {
        self.signed.body.lamport
    }

    /// The wall-clock timestamp the author recorded.
    pub fn timestamp(&self) -> u64 {
        self.signed.body.timestamp
    }

    /// The signed envelope body.
    pub fn body(&self) -> &EventBody {
        &self.signed.body
    }
}

/// One page of a newest-first walk.
///
/// `more` names whether older events remain. `cursor` is the oldest event in
/// `items` and is what a caller passes back to continue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub more: bool,
    pub cursor: Option<Cursor>,
}

impl Page<Event> {
    /// Build a page from events in any order.
    pub(crate) fn from_events(events: Vec<Event>, more: bool) -> Self {
        let mut events = events;
        sort_newest_first(&mut events, |event| event.cursor.to_sync());
        let cursor = events.last().map(|event| event.cursor.clone());
        Self {
            items: events,
            more,
            cursor,
        }
    }

    /// A page with no events and no further pages.
    pub(crate) fn empty() -> Self {
        Self {
            items: Vec::new(),
            more: false,
            cursor: None,
        }
    }

    /// Build a forward page from events in any order.
    ///
    /// The items are ordered oldest first, the direction a transcript appends
    /// in, and `cursor` names the newest event so passing it back continues
    /// strictly forward.
    pub(crate) fn from_forward_events(events: Vec<Event>, more: bool) -> Self {
        let mut events = events;
        sort_oldest_first(&mut events, |event| event.cursor.to_sync());
        let cursor = events.last().map(|event| event.cursor.clone());
        Self {
            items: events,
            more,
            cursor,
        }
    }
}

/// Sort `items` in ascending `(lamport, event_id)` order.
pub(crate) fn sort_oldest_first<T>(items: &mut [T], cursor: impl Fn(&T) -> SyncCursor) {
    items.sort_by_key(|item| cursor_key(cursor(item)));
}

/// Sort `items` in descending `(lamport, event_id)` order.
///
/// Generic over the item so both a page of [`Event`] and a test can use the
/// exact comparator the pagination depends on.
pub(crate) fn sort_newest_first<T>(items: &mut [T], cursor: impl Fn(&T) -> SyncCursor) {
    items.sort_by_key(|item| std::cmp::Reverse(cursor_key(cursor(item))));
}

fn cursor_key(cursor: SyncCursor) -> (u64, Option<EventId>) {
    (cursor.lamport, cursor.event_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event_id(byte: u8) -> EventId {
        EventId([byte; 32])
    }

    #[test]
    fn a_cursor_round_trips_and_pages_order_newest_first() {
        let position = SyncCursor {
            lamport: 7,
            event_id: Some(event_id(3)),
        };
        let cursor = Cursor::from_sync(position);
        assert_eq!(cursor.to_sync(), position);

        // Three events, deliberately supplied out of order.
        let mut items = [
            (1u64, Some(event_id(1))),
            (3, Some(event_id(9))),
            (2, Some(event_id(4))),
            (3, Some(event_id(2))),
        ];
        sort_newest_first(&mut items, |item| SyncCursor {
            lamport: item.0,
            event_id: item.1,
        });
        assert_eq!(
            items,
            [
                (3u64, Some(event_id(9))),
                (3, Some(event_id(2))),
                (2, Some(event_id(4))),
                (1, Some(event_id(1))),
            ],
            "the canonical order is descending (lamport, event_id)"
        );
    }
}
