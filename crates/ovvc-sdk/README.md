# ovvc-sdk

A documented client SDK over the local ovvc daemon. It attaches through the
existing `ovvc-remote` facade, keeps the postcard wire types out of its public
signatures, and returns one error taxonomy for every layer.

This is the first implementation slice (Phase 7.9 Stage 1). The wire protocol
is the stable contract; the Rust API may change.

## Example

```rust
use ovvc_sdk::{AttachOptions, Capabilities, Delivery, Sdk};

fn main() -> ovvc_sdk::Result<()> {
    let sdk = Sdk::attach("/home/me/.local/share/ovvc", AttachOptions::default())?;
    let guild = sdk.guilds()?.into_iter().next().expect("a guild");
    let channel = sdk.channels(guild.id)?.channels[0].id;
    let mut stream = sdk.subscribe(guild.id, 50)?;

    for event in sdk.history(guild.id, channel, 50)?.items {
        println!("{}: {:?}", event.timestamp(), event.body().kind);
    }
    sdk.send(guild.id, channel, "hello")?;

    match stream.recv()? {
        Some(Delivery::Event(event)) => println!("live {}", event.id()?),
        Some(Delivery::Resync { skipped }) => println!("lost {skipped}; reload"),
        _ => {}
    }
    assert!(sdk.capabilities().contains(Capabilities::ATTACH));
    Ok(())
}
```

## Surface

- `Sdk::attach(data_dir, AttachOptions)` starts or attaches to the daemon;
  `Sdk::connect(endpoint)` attaches to an explicit transport with no discovery.
- Guilds, channels and members: `guilds`, `guild`, `create_guild`, `channels`,
  `create_channel`, `members`, `profile`, `set_profile`.
- History: `history` (newest first), `history_back` with an opaque `Cursor`,
  `history_forward` (oldest first, same cursor type) and `events_forward` for
  the guild-wide log; `event` fetches one event by id.
- Read state: `mark_read`, `read_cursor` (the stored per-channel watermark) and
  `unread` (per-channel counts).
- Writes: `send`, `reply`, `edit`, `delete`, `react`, `unreact`.
- Permissions: `permissions(guild, channel)` returns the local author's
  effective bits as a `Permissions` value (`Permission` constants are
  re-exported from `ovvc-core`). Presentation-only: a channel the author cannot
  see still answers, without `VIEW_CHANNEL`.
- `subscribe(guild, backlog) -> Subscription`: a merged recent backlog, then
  live `Delivery` values. A daemon gap is surfaced as `Delivery::Resync
  { skipped }`, never swallowed.
- Blobs: `put_blob`; `get_blob` returns `Option<BlobReader>`, and the reader
  yields bounded chunks without allocating a second copy of the blob.
- Presence and typing: `join`, `leave`, `control_snapshot`, `set_presence`,
  `set_typing`.
- Voice: `voice_join`, `voice_leave`, `voice_snapshot`, `set_voice_state`,
  `start_dm_call`.
- Notifications: `notification_settings` and the per-field setters.
- Search: `search`.
- Handshake: `SDK_VERSION`, `MIN_DAEMON_VERSION`, `Capabilities` (a local
  bitmask derived from the daemon's advertised names and runtime report).
- Errors: one `Error` with `kind`, `class`, `message` and `is_retryable()`.

## Versioning

There are two contracts and only one is stable.

- **The wire is stable.** `Frame`/`Op`/`Reply`/`DaemonEvent` shapes are pinned
  by `IPC_PROTOCOL` in `docs/VERSIONS.md`. A daemon and SDK on the same major
  keep talking when only additive frames changed.
- **The Rust API may break.** There is no Rust ABI promise: a user recompiles
  on upgrade. A crate-major bump may accompany a wire-major bump or a removed
  method; a crate-minor bump may accompany a wire-major bump. The numbers move
  independently.
- `SDK_VERSION` is pinned in `docs/VERSIONS.md` and checked by
  `scripts/check-version-pins.sh`.
- Attach refuses a daemon whose wire major this build does not speak, and a
  daemon older than `MIN_DAEMON_VERSION`, with a message naming both versions.
  A missing capability refuses only the method that needs it, before any
  request is sent.

## Deliberately not implemented in this slice

- **Chunked blob transfer.** The wire still moves one whole blob per frame.
  `BlobReader` yields bounded chunks, but the bytes arrived in one frame, so
  the daemon-side memory cost is unchanged. True streaming needs new ops.
- **Unread count in the read-cursor reply.** `Op::ReadCursor` returns the
  stored watermark; the count is a separate `unread()` call because folding
  every channel is not cheap.
- **Plugin manager.** No daemon plugin host or `plugins` capability exists.
- **Capability enforcement status.** Admission and roles are not reported as
  enforced or unenforced.
- **Typing throttle and presence keepalive.** The SDK sends one typing frame
  per call and does not refresh a presence lease on a timer.
- **Audio device picker and video capture controls** on the SDK surface, even
  though the facade has them.
- **DM listing/opening and invites** as SDK methods; `start_dm_call` is present
  because it was a facade gap.
- **Shutdown and raw ops.** The daemon-admin surface stays off the SDK.
- **HTTP/SSE bridge and schema generation.**
