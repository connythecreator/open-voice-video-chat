# Store sharding for the redb index

Date: 2026-12-11
Status: implemented on the `db-shard` branch; events, per-guild indexes and
attachments are sharded, the global id directory and guild list remain in one
meta shard.

## Intent

One `index.redb` held every guild, channel, member, read marker and event
location for the whole node. Every post took a write transaction on that one
file, so two busy communes contended for the same database lock, and a store
with many communes could not be backed up, moved or repaired one commune at a
time.

This pass splits the index by commune. The event segment logs were already
per-guild (`<root>/guilds/<guild_hex>/events/`) and stay exactly where they
were; only the redb index is re-partitioned. The `Storage` API is unchanged, so
frontends, transports and the client facade do not change.

The goal is isolation and predictable file ownership, not a distributed
database. There is no cross-shard transaction and no rebalancing; the shard key
is derived from content, so a guild's shard never moves.

## Shard key

- **Commune (guild) id** is the shard key for all chat data: events, messages,
  edits, reactions, channels, categories, members, read markers, clocks and
  layout. Every value that belongs to a guild is written to that guild's shard,
  keyed by the same `guild_id || …` keys the single-file store used.
- **Attachment content hash** is the shard key for blobs. The blob API is
  `put_blob(id, bytes)` / `get_blob(id)` with no guild argument, and the same
  bytes are shared by every message that references them, so content is the
  only key that keeps `get_blob` single-shard. `attachment_for_file` names a
  blob by its BLAKE3 hash, so the bucket is stable for all time.
- **Meta** is its own shard (the old `index.redb`). It holds the two tables
  that are global by construction: the guild directory and the event-id
  directory.

Guild shards are addressed by `guild_id.to_hex()`. A guild id is random (or
derived for a DM from the two author keys), so shards are spread across the
directory and never need a range map.

## File layout

```
<root>/
  index.redb                     meta shard: GUILDS, EVENTS_BY_ID, FORMAT, META_SOURCE (guild claims)
  index.legacy.redb              a pre-sharding index moved aside by migration (may be absent)
  shards/
    <guild_hex>.redb             one index shard per commune
  blobs/
    <nn>.redb                    16 content shards, nn = high nibble of the hash
  guilds/
    <guild_hex>/events/          unchanged segment logs (source of truth)
```

Every `*.redb` file is created `0600`; `shards/` and `blobs/` are `0700`.

Table placement:

| Table | Shard |
| --- | --- |
| `FORMAT` | meta |
| `GUILDS` | meta |
| `EVENTS_BY_ID` | meta (value is a 48-byte `EventRef`: guild id + location) |
| `META_SOURCE` (guild row, key prefix `g`) | meta |
| `CHANNELS`, `MEMBERS`, `CATEGORIES`, `CHANNEL_LAYOUT` | guild |
| `EVENTS_BY_GUILD`, `EVENTS_BY_CHANNEL` | guild |
| `AUTHOR_STATE`, `GUILD_CLOCK`, `READ_STATE` | guild |
| `META_SOURCE` (channel/member/layout/category rows) | guild |
| `BLOBS` | content shard |

`META_SOURCE` exists in both shard kinds on purpose: a metadata claim and the
row it protects are written in the same transaction, and the guild row's claim
lives beside `GUILDS` in the meta shard.

## Invariants

1. **One guild, one shard.** An event whose signed `guild_id` is `g` is only
   ever indexed in `shards/g.redb`. Import validation and recovery both reject
   a record found under another guild's log.
2. **The logs are canonical, except for attachment bytes.** Every redb shard is
   a derived index, *except* the blob shards: an event names a file by hash, so
   `blobs/<nn>.redb` is the only copy of an attachment's bytes. Deleting
   `index.redb` or a guild shard never loses a signed event; the next
   `Store::open` rebuilds the missing index from `guilds/<hex>/events/`.
   Deleting a blob shard does lose that file, so migration copies blobs out of
   a pre-sharding index before it is set aside, and the legacy file is kept
   until they have been verified.
3. **Locations are guild-local.** `EventLocation` is unique only within one
   guild's segment directory, so `EVENTS_BY_ID` stores the owning guild id
   next to the location. `get_event(guild, id)` returns `None` when the
   directory names a different guild, which prevents the first-record
   location collision from returning another guild's event.
4. **No cross-shard transaction.** An append commits the guild shard first and
   the meta directory second. If the meta commit fails after the payload and
   guild shard are durable, `commit_event_indexes` runs recovery, which
   rebuilds the meta row from the log before the call returns. The reverse
   order (meta first) would advertise an event whose body is not yet visible.
5. **A guild row and its claim are in the same shard.** `GUILDS` and the `g`
   claim in `META_SOURCE` both live in the meta shard, so a wiped meta shard
   rebuilds the guild list together with the claim that gates it.
6. **Content shards are append-idempotent.** `put_blob` writes the bytes under
   the hash the caller supplied after re-hashing them; the bucket is a pure
   function of that hash.
7. **Reads create nothing meaningful.** A read of an unknown guild may create
   an empty shard file (the router opens lazily), but it holds no rows and the
   next `Store::open` drops every shard that has no event-log directory.

## Write protocol

A local append (`append_new_event`) and an imported event both end in
`try_commit_event_indexes`:

1. `shards/<guild>.redb` write transaction: `EVENTS_BY_GUILD`,
   `EVENTS_BY_CHANNEL`, `AUTHOR_STATE`, `GUILD_CLOCK`, and the event-kind
   metadata rows (`CHANNELS`, `MEMBERS`, `META_SOURCE`, `READ_STATE`, …).
2. `index.redb` write transaction: `EVENTS_BY_ID` and, for `GuildCreated`,
   `META_SOURCE` + `GUILDS`.
3. Commit the guild shard, then commit the meta shard.

Recovery is two passes over the logs:

1. For each guild log, repair the tail, collect the surviving locations and
   prune stale location rows in that guild's shard. Drop shard files with no
   log directory. Prune `EVENTS_BY_ID` and `GUILDS` rows that no log backs.
2. Re-index any event the meta directory does not know, or every event of a
   guild whose shard file had to be created during this open. A guild shard
   lost on its own is rebuilt even when `index.redb` still claims the events
   are indexed.

## Creation path

`Store::open` calls `ShardRouter::open`, which:

1. creates the private `shards/` and `blobs/` directories,
2. decides whether `index.redb` is a shard-format meta shard by reading the
   `FORMAT` marker,
3. opens or creates the meta shard and initializes its tables,
4. stamps `shard_format = 1`.

A guild's shard is created lazily on the first write or index read for that
guild (`ShardRouter::guild_db`), which also initializes its tables. A blob
shard is created on the first `put_blob`/`get_blob` that hashes into its bucket.
The first `GuildCreated` event creates the guild's log directory, its shard and
its meta `GUILDS` row in one logical append.

## Migration path

The event logs are the source of truth, so migration is a rebuild, not a copy:

1. On open, if `index.redb` exists and has no `FORMAT` marker, it is a
   pre-sharding index. Every row of its `BLOBS` table is copied into the blob
   shard its hash selects. Only after that succeeds is it renamed to
   `index.legacy.redb` and a fresh meta shard created. A previous
   `index.legacy.redb` is migrated the same way before it is replaced, so an
   interrupted upgrade cannot destroy the only copy of an attachment.
2. `recover` scans every `guilds/<hex>/events/` log and re-indexes each event
   into its guild shard and the new meta directory.
3. The old index is left in place for inspection; nothing reads it again. It
   can be deleted once the rebuilt guild shards and the copied attachments have
   been verified.

Because the logs are canonical this is lossless for events. Attachment bytes
are not in the logs, which is why step 1 copies them and why the legacy file
must be kept until step 3's verification. A caller that opens a pre-sharding
store pays one full re-index on the first open after the upgrade; later opens
are incremental. There is no online migration and no mixed-mode reader: a store
is either a legacy single file or the sharded layout.

## What is sharded in this pass

- Per-guild index tables: events by guild/channel, author state, guild clock,
  channels, categories, channel layout, members, read markers, metadata claims.
- Event-id directory and guild directory in the meta shard, with the guild
  recorded alongside each location.
- Attachment bytes in 16 content shards.
- `Store::open` and the whole `Storage` surface; callers do not change. The
  daemon reaches the store through `ovvc-client`, so it is sharded without a
  separate wiring change.

## What is still unsharded / planned

- **Meta shard size.** `EVENTS_BY_ID` grows with the total event count of the
  node and is a single file. It is small (48 bytes per event) but it is the
  remaining global write point. Planned: shard it by the first byte of the
  event id, with `has_event`/`get_event` routing by id, and move `GUILDS` to a
  per-prefix directory shard.
- **Guild list reads.** `list_guilds` iterates the meta `GUILDS` table. Fine
  for the commune counts this node targets; a directory shard would bound it.
- **Blob shard count.** Fixed at 16 buckets. It is a constant, not a scaling
  knob; a future pass can raise it with a format version and a migration that
  re-buckets content by hash.
- **Shard eviction and archival.** Removing a guild deletes its rows, not its
  shard file; a later pass can drop or archive a shard whose guild was left and
  whose log is gone.
- **Per-shard locking.** Today one `Store` is serialized by the caller's mutex.
  The shard boundary is in place to move to per-shard locks (one writer per
  guild) without changing callers.
- **Shard handle cache.** `ShardRouter` keeps every guild shard it has opened
  for the process lifetime. Fine for the commune counts this node targets; an
  LRU or refcounted close is planned before a node with thousands of communes.
- **Identity/config.** These are not stored by `ovvc-store`; they live in
  `ovvc-config`. They stay outside this shard scheme.
- **Cross-shard transactions.** Not provided. An operation must name one guild;
  this matches the existing `Storage` API, which is guild-scoped everywhere.
- **Compaction / vacuum.** redb files are opened as before; there is no new
  compaction step in this pass.
