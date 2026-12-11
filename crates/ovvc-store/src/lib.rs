//! The default on-disk [`Storage`] backend for ovvc.
//!
//! This crate is deliberately one implementation among many: it owns nothing
//! but persistence. Frontends, transports, and the client facade talk to
//! [`ovvc_core::Storage`], so an application can swap this crate out for an
//! in-memory, SQLite, or browser-storage backend without changing anything
//! above it.
//!
//! The index is sharded by commune: `index.redb` is a small meta shard and each
//! guild's tables live in `shards/<guild_hex>.redb`, created on demand. Event
//! segment logs stay under `guilds/<guild_hex>/events` and remain the source of
//! truth; a guild shard can be deleted and rebuilt from them at any time.
//!
//! Attachment bytes are the exception: `blobs/<nn>.redb` holds the only copy
//! of a file whose hash an event names, so a blob shard is primary storage, not
//! an index. A pre-sharding `index.redb` is copied into the blob shards before
//! it is moved aside to `index.legacy.redb`, and that file is kept until the
//! attachments have been verified. See
//! `docs/superpowers/specs/2026-12-11-store-sharding.md` for the invariants.
//!
//! ```
//! use ovvc_core::Storage;
//! use ovvc_store::Store;
//!
//! let dir = tempfile::tempdir().unwrap();
//! let mut store = Store::open(dir.path()).unwrap();
//! assert!(store.list_guilds().unwrap().is_empty());
//! ```

mod error;
mod fsutil;
mod log;
mod shard;
mod store;

pub use error::{Result, StoreError};
pub use log::{RECORD_CHECKSUM_FLAG, SEGMENT_MAGIC};
pub use shard::SHARD_FORMAT_VERSION;
pub use store::Store;
