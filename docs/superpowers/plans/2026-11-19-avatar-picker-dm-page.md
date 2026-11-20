# Avatars, pickers and the DM page Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a peer-visible avatar, native file pickers for attachments and avatars, an attachment image preview, and a DM page that is the primary surface with an optional separate window, plus a one-to-one call.

**Architecture:** Extend the signed profile event with a new tagged variant that carries an avatar hash, keep the old variant for older peers, and move IPC to 9.3/23. The GUI fetches each member's profile, fetches the avatar blob once and decodes it into a texture cache; the identicon stays the fallback. The DM page and the detached window share one `dm_window::draw`, hosted either in the main page or in a second viewport. The one-to-one call creates or finds a voice channel in the DM guild and joins it through the existing call plane.

**Tech Stack:** Rust, the existing core event log, store, client, IPC and daemon, egui and eframe 0.37, `rfd` 0.18 with the Linux portal, and the `image` crate.

**Spec:** `docs/superpowers/specs/2026-11-19-avatar-picker-dm-page-design.md`

## Global Constraints

- The identicon is the default avatar. The uploaded image replaces it only for that author.
- The avatar is per commune, uploaded as an image blob and referenced by a signed profile event.
- `MemberProfileUpdatedV2` is a new event tag. The old `MemberProfileUpdated` stays readable. The newest profile by `(lamport, event_id)` wins across both.
- IPC moves to 9.3 and version 23. Do not move an existing postcard discriminant.
- File pickers use `rfd` with `default-features = false`; Linux enables `xdg-portal`, Windows uses the native dialog. No GTK, CMake or pkg-config.
- Avatar uploads are PNG, JPEG or WebP, at most 2 MiB and 2048 px on the long edge. Decoding is bounded.
- The DM page is primary. The separate window is an option on the same page. The two never show different content.
- No ringing or notification for the one-to-one call. The peer sees the call in the open DM page.
- No placeholder string or unbacked control in a default build.
- The Windows cross-check stays green.
- Work in this session. No background agents, and at most one local model at a time.

## Review Focus

1. A new peer must pick the newest profile across the V1 and V2 tags, and the old tag must keep resolving as before. An older peer ignores the V2 tag through the existing unknown-kind path, which has its own decoder test. Task 1.
2. An avatar blob that is missing, too large, or not an image must fall back to the identicon with a notice, never a panic or a blank tile. Task 2.
3. A DM selection must keep one page and one window in sync, and a profile `[ message ]` must open the page rather than switch the commune. Task 4.
4. The one-to-one call must not claim a call state the daemon has not reported, and it must work while the commune is still online. Task 6.
5. The setup and settings avatar rows must not overlap the next row at every size. Task 2.

---

### Task 1: Avatar protocol

**Files:**
- Modify: `crates/ovvc-core/src/model.rs`, `crates/ovvc-core/src/storage.rs`
- Modify: `crates/ovvc-store/src/store.rs`
- Modify: `crates/ovvc-client/src/lib.rs`, `crates/ovvc-remote/src/lib.rs`
- Modify: `crates/ovvc-ipc/src/types.rs`, `crates/ovvc-daemon/src/daemon.rs`
- Modify: `crates/ovvc-cli/src/main.rs`, `crates/ovvc-tui/src/app.rs`, `crates/ovvc-tui/src/ui.rs`
- Test: the unit tests in those files and `crates/ovvc-daemon/tests/e2e.rs`

**Interfaces:**
- `EventKind::MemberProfileUpdatedV2 { about: String, pronouns: String, links: Vec<String>, avatar: AttachmentId }` with a new tag after 18.
- `MemberProfile.avatar: Option<AttachmentId>`.
- `Storage::set_profile(guild_id, identity, about, pronouns, links, avatar: Option<AttachmentId>)`.
- `Client::set_profile(guild_id, about, pronouns, links, avatar: Option<AttachmentId>)`.
- `Frontend::set_profile(guild_id, about, pronouns, links, avatar: Option<AttachmentId>)`.
- `Op::SetProfile { guild_id, about, pronouns, links, avatar: Option<AttachmentId> }` with `IPC_PROTOCOL` `"9.3"` and `IPC_VERSION` 23.
- `set_profile` writes V1 when the avatar is None and V2 when it is Some.

- [ ] **Step 1: Write failing core and store tests.** `the_newest_profile_wins_across_v1_and_v2` writes a V1 profile and a newer V2 profile and asserts the V2 fields and avatar. `a_v1_profile_still_resolves_without_an_avatar` asserts the old tag keeps its old shape and an empty avatar. `set_profile_with_an_avatar_writes_the_v2_tag` asserts the tag and hash. `an_unknown_event_tag_is_preserved` keeps the existing unknown-kind test passing.
- [ ] **Step 2: Run them and confirm they fail.** `cargo test -p ovvc-store -p ovvc-core avatar` and `cargo test -p ovvc-core profile`. Expected: FAIL, the tag and field do not exist.
- [ ] **Step 3: Add the event, the field and the resolution.** Add the V2 tag to the event table, validate it in the store's event validation, resolve both tags in `member_profile_inner`, and write V1 or V2 in `set_profile`. Update `MemberProfile` constructors.
- [ ] **Step 4: Add the IPC and facade fields.** Add the avatar to `Op::SetProfile` and `MemberProfile`, bump the protocol to 9.3/23, and thread the parameter through the client, remote `Frontend` and its implementations, the daemon handler and the CLI and TUI profile callers with `None`.
- [ ] **Step 5: Run the protocol tests.** `cargo test -p ovvc-core -p ovvc-store -p ovvc-ipc -p ovvc-client -p ovvc-remote -p ovvc-cli -p ovvc-tui` and `cargo test -p ovvc-daemon --test e2e`. Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -m "Carry a peer-visible avatar on the profile event"`.

### Task 2: Avatar cache, rendering, pickers and overflow

**Files:**
- Modify: `crates/ovvc-gui/Cargo.toml`, `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/src/ui.rs`, `crates/ovvc-gui/src/app.rs`, `crates/ovvc-gui/src/dm_window.rs`
- Test: `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/tests/render.rs`

**Interfaces:**
- `AppState.avatar_hashes: HashMap<AuthorId, AttachmentId>`, `avatar_bytes: HashMap<AttachmentId, Vec<u8>>`, and, under `ui`, `avatar_textures: HashMap<AttachmentId, egui::TextureHandle>`.
- `RequestTag::AvatarProfile { guild_id, author }`, `RequestTag::AvatarBlob { hash }`, `RequestTag::AvatarUpload { guild_id, about, pronouns, links }`.
- `Action::PickAvatar`, `Action::SetAvatar { path: PathBuf }`, `Action::SaveProfile` gains `avatar: Option<AttachmentId>`. Task 3 owns `Action::PickAttachment`.
- `avatar_tile(ui, author, color, presence, image: Option<&egui::TextureHandle>, t)`.
- `AppState::avatar_image(author) -> Option<&TextureHandle>` and `AppState::avatar_stale: bool`.
- `rfd` under the `desktop` feature and, on Linux, with `xdg-portal`.

- [ ] **Step 1: Write failing state and render tests.** `a_profile_avatar_hash_is_cached_and_its_blob_decodes_into_a_texture` sets a profile with an avatar hash and a Blob reply with a tiny PNG, and asserts the texture. `an_invalid_avatar_falls_back_to_the_identicon` sends garbage bytes and asserts no texture plus a notice. `the_setup_and_settings_avatar_rows_do_not_overflow` renders both and asserts the next row's top is below the avatar's bottom. `the_avatar_picker_action_does_not_open_a_dialog_in_the_render_harness` asserts the action exists without a dialog.
- [ ] **Step 2: Run them and confirm they fail.** `cargo test -p ovvc-gui --lib avatar` and `cargo test -p ovvc-gui --test render avatar`. Expected: FAIL.
- [ ] **Step 3: Add the image dependency and the cache.** Add `image` with `png`, `jpeg` and `webp` to the `ui` feature. Add the hash, bytes and texture maps and the bounded decode helper. Add the profile request, the blob fetch and the upload reply routing. The app drains a fetch queue and sends `FetchBlob`, then stores and decodes the bytes.
- [ ] **Step 4: Add the pickers and the avatar UI.** Add `rfd` under `desktop` and the Linux portal feature. Handle `Action::PickAvatar` and `Action::PickAttachment` in `app.rs`, validate the avatar, set `pending_avatar` in setup, and publish it to the first commune. In settings, send `PutBlob` then `SetProfile` with the hash and the current profile fields. Replace the fixed child rects in setup and settings with a parent row that allocates `t.avatar`. Draw the image in `avatar_tile` when a texture exists.
- [ ] **Step 5: Run the tests and both feature sets.** `cargo test -p ovvc-gui --lib`, `cargo test -p ovvc-gui --test render`, and `cargo test -p ovvc-gui --features unbacked-ui --test render`. Expected: PASS.
- [ ] **Step 6: Commit.** `git commit -m "Add avatar images, native pickers and the overflow fix"`.

### Task 3: Attachment picker and image preview

**Files:**
- Modify: `crates/ovvc-gui/src/ui.rs`, `crates/ovvc-gui/src/app.rs`, `crates/ovvc-gui/src/state.rs`
- Test: `crates/ovvc-gui/tests/render.rs`

**Interfaces:**
- `Action::PickAttachment` opens `rfd` and feeds `Action::StageAttachment { path }`. This action is added in this task.
- The composer's `[a] attach` opens the picker. The path text field is removed.
- `Action::OpenAttachment` keeps the open and download view.
- `RequestTag::AttachmentPreview { hash }`, `AppState.attachment_previews: HashMap<AttachmentId, egui::TextureHandle>` and `attachment_preview_fetching: HashSet<AttachmentId>`.
- The transcript decodes an image attachment with the same bounded helper and draws a preview.

- [ ] **Step 1: Write failing tests.** `the_attach_control_opens_the_picker_action` asserts the click emits `Action::PickAttachment` and no path field is visible. `an_image_attachment_renders_a_preview` builds a message with a PNG attachment and asserts the preview element, and a non-image attachment keeps the name row.
- [ ] **Step 2: Run and confirm failure.** `cargo test -p ovvc-gui --test render attach`. Expected: FAIL.
- [ ] **Step 3: Implement.** Route the picker action through the app. Replace the path field with a `[ pick a file ]` action and the staged chips. Decode image attachments by name or MIME, cap the preview size and draw it with a click to the existing attachment view.
- [ ] **Step 4: Run the tests.** `cargo test -p ovvc-gui --test render`. Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Open a file picker for attachments and preview images"`.

### Task 4: DM page, detach and the profile-open path

**Files:**
- Modify: `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/src/ui.rs`, `crates/ovvc-gui/src/app.rs`, `crates/ovvc-gui/src/dm_window.rs`
- Test: `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/tests/render.rs`, `crates/ovvc-gui/src/fuzz.rs`

**Interfaces:**
- `DmWindowState.detached: bool`, `channel_requested: bool`.
- `Action::OpenDmWindow` opens the page (`detached = false`). `Action::DetachDmWindow`, `Action::ReattachDmWindow`.
- `ui::draw` returns early into `dm_window::draw` when `dm.open && !dm.detached`.
- `App::draw_dm_window` draws only when `dm.open && dm.detached`; a viewport close emits `ReattachDmWindow`.
- The profile `[ message ]` reply opens the page and selects the conversation without `select_guild`.

- [ ] **Step 1: Write failing tests.** `the_dms_entry_opens_the_page_not_the_window` asserts `dm.open && !dm.detached` and the page content replaces the commune. `detach_and_close_returns_to_the_page` asserts the detached state and the reattach. `a_profile_message_opens_the_dm_page_without_switching_the_commune` asserts `selected_guild` is unchanged and `dm.selected` is the peer. `the_dm_page_renders_at_every_size`.
- [ ] **Step 2: Run and confirm failure.** `cargo test -p ovvc-gui --lib dm_page` and `cargo test -p ovvc-gui --test render dm_page`. Expected: FAIL.
- [ ] **Step 3: Implement.** Add the detached state and actions. In `ui::draw`, draw the DM page before the commune chrome when it is the page. In `App::ui`, draw the viewport only when detached and reattach on close. Change the profile DM reply to open the page and request the channel tree and history. Update the fuzz tests that used the old sidebar path.
- [ ] **Step 4: Run both feature sets.** Expected: PASS.
- [ ] **Step 5: Commit.** `git commit -m "Make the DM page primary with an optional window"`.

### Task 5: DM search

**Files:**
- Modify: `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/src/dm_window.rs`, `crates/ovvc-gui/src/app.rs`
- Test: `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/tests/render.rs`

**Interfaces:**
- `DmWindowState.search_query: String`, `search_hits: Vec<SearchHit>`, `searching: bool`, `searched_query: Option<String>`.
- `RequestTag::DmSearch { guild_id }` and `Action::OpenDmSearchHit { event_id }`.
- The DM header's `[search]` toggles a query field. A hit opens the DM conversation and jumps to the event in the DM transcript, not the commune.

- [ ] **Step 1: Write failing tests.** `a_dm_search_reply_fills_only_the_dm_hits` and `the_dm_search_does_not_touch_the_commune_search`.
- [ ] **Step 2: Run and confirm failure.**
- [ ] **Step 3: Implement.** Send `Op::Search` for the DM guild, route the reply into the DM state and render the hits in the DM transcript with the existing hit row style.
- [ ] **Step 4: Run and pass.**
- [ ] **Step 5: Commit.** `git commit -m "Add search to the DM page"`.

### Task 6: One-to-one call from the DM page

**Files:**
- Modify: `crates/ovvc-ipc/src/types.rs`, `crates/ovvc-daemon/src/daemon.rs`
- Modify: `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/src/dm_window.rs`, `crates/ovvc-gui/src/app.rs`, `crates/ovvc-gui/src/ui.rs`
- Test: `crates/ovvc-daemon/tests/dm_call_e2e.rs` (new), `crates/ovvc-gui/src/state.rs`, `crates/ovvc-gui/tests/render.rs`

**Interfaces:**
- `Op::StartDmCall { guild_id } -> Reply::DmCall { channel_id, snapshot: VoiceSnapshot }` appended after the existing ops. `IPC_PROTOCOL becomes `"9.4"` and `IPC_VERSION` 24. The daemon finds or creates the `call` voice channel in the DM guild and joins it through the same internal path as `VoiceJoin`.
- `RequestTag::DmControl { guild_id, session_id }`, `DmVoice { guild_id, channel_id }`, `DmVoiceAudio { guild_id, channel_id }`, `DmVoiceJoin { guild_id, channel_id }`, `DmVoiceLeave { guild_id, channel_id }`, `DmVoiceState { guild_id, channel_id }`.
- `DmWindowState.call_channel: Option<ChannelId>`, `call_voice: Option<VoiceSnapshot>`, `call_control: Option<ControlSnapshot>`, `call_audio: Option<VoiceAudioStats>`, `call_error: Option<String>`.
- The page's `[call]` sends `StartDmCall`; `[join]`, `[mute]`, `[deafen]`, `[ptt]`, `[leave]` use the existing voice ops with DM tags. The call bar and `ui::draw_call_stage` are shown below the transcript.

- [ ] **Step 1: Write failing daemon and GUI tests.** The daemon test starts two real daemons, opens a DM, sends `StartDmCall` on A, joins on B, and asserts both `VoiceSnapshot`s name the same channel and the audio counters advance. The GUI tests assert the call bar in idle, joining and joined states and that no call state is shown without a snapshot.
- [ ] **Step 2: Run and confirm failure.**
- [ ] **Step 3: Implement.** Add the op, the daemon helper, the DM request tags and the state routing. Add the call bar and the stage. Keep the commune call untouched.
- [ ] **Step 4: Run the daemon test alone and with the GUI suites.**
- [ ] **Step 5: Commit.** `git commit -m "Add a one-to-one call to the DM page"`.

### Task 7: Small fixes, release sweep and review

**Files:**
- Modify: whatever the sweep finds, plus the checklist and progress notes
- Test: every GUI suite, the workspace suites, the Windows cross-check

**Interfaces:**
- Consumes all earlier tasks.
- Produces the final default build with no placeholder text or gated control, and the real-run record.

- [ ] **Step 1: Fix the startup status copy and the remaining spacing differences that the checklist lists.** Add tests where a backed status changes.
- [ ] **Step 2: Run the absence sweep and both feature sets.**
- [ ] **Step 3: Run the workspace check, clippy with `-D warnings`, the Windows cross-check, and `cargo test --workspace --locked --no-fail-fast`.**
- [ ] **Step 4: Real run.** Use the native picker to attach a file and upload an avatar, open the DM page, detach and reattach it, search, and start and join a one-to-one call where a second daemon is available. Record the result.
- [ ] **Step 5: Final review, update the checklist, and commit.** `git commit -m "Complete the avatar, picker and DM page work"`.

## Self-Review

- Spec coverage: the avatar protocol, GUI cache, pickers, attachment preview, DM page and detach, profile-open path, search, call, small fixes and release verification each have a task.
- The V1 and V2 profile tags are handled together, and the old decoder behaviour is tested.
- The default identicon remains, and the image is a replacement only when a valid blob decodes.
- The DM page and window share one draw function and one state.
- The call has a real two-daemon test, and no ringing is claimed.
- The plan leaves the `rfd` target dependency layout, the avatar visual sizing and the call bar layout to the builder.
