# Avatars, file pickers and the DM page

Status: proposed, 2026-11-19.

## Intent and why

The parity pass left three visible gaps. The identicon tiles overflow their
rows in setup and settings and overlap the text below them. The attachment
control asks for a path instead of opening a file picker, and there is no way
to upload an avatar image at all. Direct messages live in a separate window
that the commune still treats as a special guild, as opposed to the design's
DM page, which is the primary surface and can optionally be detached.

The default avatar stays the identicon. When a person uploads an image, that
image becomes their profile avatar and every peer who can decode it sees the
image instead of the identicon.

## Goals

- Fix the avatar overflow in setup and settings by allocating the tile in the
  parent row at the theme avatar size.
- Add a profile avatar that is peer-visible, carried by a new profile event and
  the existing blob store.
- Open a native file picker for the composer attachment control and for the
  avatar upload, through the desktop portal on Linux and the native dialog on
  Windows.
- Show an attached image as a preview in the transcript, while keeping the
  existing open and download actions.
- Make the DM page the primary direct-message surface in the main window, with
  a detach action that moves the same page into a second window, and a close
  action that returns to the page.
- Open a DM from a member profile in the DM page, not by switching the commune
  selection.
- Add DM search and a working one-to-one call from the DM page.
- Fix the remaining small copy, spacing and startup status differences where
  the backing exists.

## Non-goals

- A global avatar shared across every commune. The profile is per commune, so
  an avatar is published to the commune it was set in.
- Video source enumeration, the plugin host, or a ringing and notification
  flow for a one-to-one call.
- TUI pixel parity. The TUI keeps the same copy rules and identicon fallback.
- Replacing the identicon default with letters.

## Anti-goals

- An avatar upload that is silently local-only while the UI implies peers see
  it.
- A file picker that brings GTK, CMake or pkg-config into the build.
- A DM page and a DM window that draw different content or keep two homes for
  the same selection.
- A call control that claims a call is ringing or active when the daemon has
  not reported it.
- New placeholder strings in a default build.

## Constraints

- IPC moves from 9.2/22 to 9.3/23 because `Op::SetProfile`,
  `MemberProfile` and the profile reply gain an avatar field.
- The profile event is additive at the event-kind level. `EventKind` gains a
  `MemberProfileUpdatedV2` tag with an optional avatar hash. The old tag stays
  for decoding, and the newest profile by `(lamport, event_id)` wins across
  both. The event body version stays 2 because the tag is new and unknown tags
  are preserved.
- `set_profile` writes the old event when there is no avatar and the V2 event
  when there is one, so an older peer still sees bio, pronouns and links but
  not the avatar.
- The avatar is an image blob in the existing `PutBlob`, `GetBlob` and
  `FetchBlob` path. Uploads are validated as PNG, JPEG or WebP, at most 2 MiB
  and 2048 pixels on the long edge, and decoded into a bounded RGBA texture.
- The file picker is `rfd` with `default-features = false`. Linux enables
  `xdg-portal`; Windows uses its native dialog. No GTK and no CMake.
- The theme stays the source for colours, type, the avatar size and the
  identicon. The uploaded image is drawn inside the same square and border as
  the identicon.
- The Windows `x86_64-pc-windows-msvc --all-targets` cross-check stays green.

## Approaches

### Avatar transport

1. A new `MemberProfileUpdatedV2` event with `avatar: Option<AttachmentId>`,
   the hash pointing at an image blob. Chosen. It is peer-visible, reuses the
   blob layer, and keeps old peers reading the old profile fields.
2. A local-only avatar with no protocol change. Rejected because the upload
   would imply a shared avatar that peers cannot see.
3. An avatar carried in a normal message or in the `links` list. Rejected
   because it pollutes the profile or the transcript and breaks the meaning of
   those fields.

### Avatar fetch in the GUI

1. Fetch each member's profile with `GetMember` when the guild loads, cache the
   avatar hash, then fetch the blob once. Chosen for the first pass. It adds N
   profile reads for a guild but no new bulk protocol.
2. Add a bulk `ListMemberAvatars` op. Cleaner for large guilds, more protocol
   surface. The first pass can move to this if the N reads are measurable.
3. Put the avatar hash in `MemberInfo` and the roster. Cleanest for the UI, but
   it widens every roster construction and test.

### File picker

1. `rfd` with `xdg-portal` on Linux and the native dialog on Windows. Chosen.
   It matches the request and adds no native build tooling.
2. A themed pure-egui file dialog. Rejected as it is not the OS picker and adds
   a custom browser.

### DM page

1. One `dm_window::draw` hosted as a full page when `dm.open` and
   `!dm.detached`, and in the second viewport when `dm.detached`. Chosen. The
   page and window cannot drift.
2. Keep the separate window only. Rejected as the user asked for the page to be
   primary.
3. Duplicate the page and window content. Rejected because the two would drift.

### One-to-one call

1. Create or find a voice channel named `call` in the DM guild, join it with
   `VoiceJoin`, and request the DM guild's control and voice snapshots with DM
   request tags. Chosen. It uses the existing call plane and control election.
2. Reuse the DM text channel as a call session. Rejected because the daemon
   refuses a non-voice channel.
3. Defer. The user chose to build the call now.

The first pass has no ringing. The peer sees the call in the DM page when it is
open and can join. A notification and ring flow is a later feature.

## Design

### Avatar protocol

- `core`: `EventKind::MemberProfileUpdatedV2 { about, pronouns, links, avatar:
  Option<AttachmentId> }` gets a new tag. `MemberProfile` gains `avatar:
  Option<AttachmentId>`. The profile resolution considers both kinds and
  returns the avatar from the newer V2 event.
- `store`: `set_profile` takes an optional avatar hash and writes V1 when it is
  None, V2 when it is Some. `member_profile_inner` reads both.
- `ipc`: `Op::SetProfile` gains `avatar: Option<AttachmentId>`. IPC protocol
  becomes 9.3 and version 23. The capability list is unchanged.
- `client` and `remote`: `set_profile` signatures gain the avatar and expose it
  through `Frontend`.
- `daemon`: the `SetProfile` handler passes the hash. The blob is already in the
  store because the frontend sends `PutBlob` first.
- `gui`: the avatar cache holds `AttachmentId -> TextureHandle` and
  `AuthorId -> AttachmentId`. On guild load it asks `GetMember` for each member.
  A profile reply with an avatar hash fetches the blob with `FetchBlob`, decodes
  it once and caches the texture. An invalid or missing image falls back to the
  identicon with a user notice, not a fake avatar.
- `avatar_tile` takes an optional texture. The identicon is the default. The
  image fills the same square with the same border and presence pip.
- Upload validation lives in one helper in the GUI and in the daemon's blob
  path is bounded by the existing attachment limit. The GUI checks the image
  type, 2 MiB and 2048 px before it sends anything.

### Avatar UI and the overflow

- In setup and settings, draw the avatar with `avatar_tile` directly in the
  parent horizontal row, or in an `allocate_ui_with_layout` sized to
  `t.avatar`, so the row height includes the tile. Remove the fixed child rects
  that clip or overlap the next line.
- Setup: an avatar picker and a bio field. A chosen image is shown from local
  bytes and kept as `pending_avatar`. There is no commune during setup, so it
  is published to the first commune selected or created, in the same place the
  pending display name is published. The setup copy says it is applied to the
  first commune.
- Settings: the avatar row shows the current image or identicon, a `[ pick ]`
  action, and `[ use identicon ]` to clear the avatar. The pick opens the native
  dialog. The selected image is sent with `PutBlob`, then `SetProfile` carries
  the hash and the current profile fields.
- The file picker is an action, `Action::PickAvatar` and
  `Action::PickAttachment`, handled in `app.rs` so the UI remains testable with
  an injected path.

### Attachment picker and preview

- The composer's `[a] attach` opens the native picker and stages the chosen
  file. The path text field is removed because the picker is the real control.
- A staged file keeps its chip and can be removed. A post sends the same bytes
  as today.
- An image attachment in the transcript is decoded with the `image` crate and
  drawn as a bounded preview. A click opens the existing attachment view with
  its open and download actions. A non-image attachment keeps the name and size
  row.

### DM page and detach

- `DmWindowState` gains `detached: bool` and `channel_requested: bool`.
- `[dms]` opens the DM page: `open = true`, `detached = false`. `ui::draw` sees
  that state before the commune chrome and draws `dm_window::draw` as the full
  page, then returns. The page has its own `[o] window` and `[x]` controls.
- `[o] window` sets `detached = true` and focuses the viewport. The detached
  viewport draws the same `dm_window::draw` with `detached = true`. Its close
  request sets `detached = false`, returning the same page to the main window.
  `[x]` sets `open = false` and returns to the commune.
- A profile's `[ message ]` action opens the DM page and selects the
  conversation. It no longer calls `select_guild` for the DM.
- The app loads the selected DM's channel tree and history with the existing DM
  request tags. The page's conversation list, transcript, profile, composer and
  status row are the Task 8 versions.
- DM search: the page header gets `[search]`, a query field and the DM's own
  hits. It uses `Op::Search` on the DM guild and shows hits in the transcript,
  with the same `OpenSearchHit` behaviour for the DM page.
- The page and the window share the same state. Selecting a conversation,
  sending, searching and calling in either one updates the other.

### One-to-one call from the DM page

- `[call]` in the DM page:
  1. Ensure the DM guild has a voice channel named `call`. If it does not, send
     `Op::CreateChannelIn { guild_id, name: "call", kind: Voice, parent: None }`
     and wait for the created channel.
  2. Send `VoiceJoin` on that channel with the current mute, deafen and
     push-to-talk flags.
  3. Request the DM guild's `ControlSnapshot`, `VoiceSnapshot`, `ConnectionState`
     and `VoiceAudio` with DM request tags, so the page can show the roster,
     the call state and the media counters.
- When a call exists and the local member is not in it, `[join]` joins the same
  channel. When in, the page shows `[mute]`, `[deafen]`, `[ptt]`, `[leave]` and
  the call roster. The camera grid and share stage are shown below the
  transcript when the call is joined.
- No ringing and no notification. The peer sees the call while its DM page is
  open. If the daemon refuses the second online guild or the control session,
  the page shows the daemon error and no call state.
- The call bar and the page's call state are render-tested. A real two-daemon
  test creates the voice channel, joins both sides and asserts the control
  snapshot and audio counters.

### Small fixes

- The main status bar's compact find is already moved. The avatar rows are the
  remaining overflow.
- The startup loader's stage status copy is compared to the design and the
  backed statuses are aligned. A status that would need an unbacked datum is
  left out rather than invented.
- The attachment view gets the image preview and keeps the open and download
  actions. No placeholder is added.
- The DM call's `[call]` control is present only when the daemon advertises the
  voice capability and the DM guild is online.

## Verification

- Core and store tests for the V2 event, profile ranking and the avatar field.
- IPC tests for the profile shape, the version fence and round trips.
- GUI state tests for the avatar cache, blob fetch, decode failure and the
  picker actions with an injected path.
- Render tests for an avatar image tile and the identicon fallback, the fixed
  setup and settings rows at every size, the DM page, the detach and reattach
  states, DM search and the call bar.
- A real two-daemon test for the peer-visible avatar and the one-to-one call.
  The avatar test uploads an image on A and asserts B fetches and decodes it.
  The call test creates the DM voice channel, joins both members and asserts
  the control snapshot and audio counters.
- The real GUI run with the native portal where a portal is available, and the
  Windows cross-check.
- The default build still has no placeholder string and no gated control.

## Order of work

1. Avatar event V2, store resolution, `MemberProfile` and the IPC shape. Tests.
2. Avatar blob upload, fetch, decode, cache and rendering. The identicon stays
   the default. Setup and settings pickers, pending publish and the overflow
   fix.
3. Attachment picker and image preview.
4. DM page as the primary page, detach and reattach, and the profile-open path.
5. DM search.
6. One-to-one DM call, call bar, roster and the real two-daemon test.
7. Startup status and spacing pass.
8. Release sweep and final review.

## What is left to the builder

- The exact `rfd` target dependency layout that keeps the Windows cross-check
  green.
- Whether the N per-member profile reads are acceptable on the first pass or the
  bulk avatar op is needed.
- The exact visual size of the image inside the avatar tile and the attachment
  preview.
- The call bar's exact layout inside the DM page.
