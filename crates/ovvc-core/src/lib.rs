pub mod error;
pub mod identity;
pub mod invite;
pub mod mentions;
pub mod model;
pub mod storage;
pub mod timeline;

pub use error::{CoreError, Result};
pub use identity::Identity;
pub use invite::{Invite, InviteBody};
pub use mentions::{has_mention_syntax, parse_mentions};
pub use model::{
    AuthorId, ChannelId, ChannelMeta, EventBody, EventId, EventKind, GuildId, GuildMeta,
    MAX_EMOJI_BYTES, MAX_MENTIONS, MemberInfo, SearchHit, SignedEvent,
};
pub use storage::{CreatedGuild, EventPage, SharedStorage, Storage, SyncCursor, shared_storage};
pub use timeline::{Reaction, ReplyRef, TimelineEntry, timeline};
