# GUI parity checklist

Status: first pass, 2026-11-19. This is the working record for the parity pass.
The live OpenPencil document (`ovvc-design/Icon.fig`, `tab-1`) is the authority.
`COPY-INVENTORY.md` is historical where it disagrees.

How to use it: each screen task reads its rows, applies the differences against
the live document, then updates the row with what changed. A row is not closed
until the render test for the screen passes and the screenshot has been
compared again.

Harness:

- `cargo test -p ovvc-gui --test render parity_screenshots_are_written`
- Current screenshots and text dumps: `target/design-preview/current/`
- Design exports: `target/design-preview/` (one file per frame)

Owners:

| Design frame | Design export | Current export | Owner |
| --- | --- | --- | --- |
| 10 Main chat default | `main-chat.png` (top) | `current/main-chat.png` | Task 8 |
| 10 Main chat expert | `main-chat.png` (bottom) | `current/main-chat-expert.png` | Task 8 |
| 11 DM Ada | `dm-ada.png` | `current/dm-window.png` | Tasks 3-5, 8 |
| 11 DM Ada expert | `dm-ada-expert.png` | none | Tasks 3-5 |
| 11 Commune and DM board | `dm-board.png` | n/a | Tasks 3-5 |
| 12 Voice joined | `voice-joined.png` | `current/voice-joined.png` | Task 9 |
| 12 Voice not joined | `voice-not-joined.png` | `current/voice-not-joined.png` | Task 9 |
| 12 Voice expert | `voice-expert.png` | `current/voice-expert.png` | Task 9 |
| 13 Settings user | `settings-user.png` | `current/settings-user.png` | Task 6 |
| 13 Settings V2 | `settings-voice-video.png` | `current/settings-voice-video.png` | Task 6 |
| 13 Settings network | `settings-network.png` | `current/settings-network.png` | Task 6 |
| 13 Settings preferences | `settings-preferences.png` | `current/settings-preferences.png` | Task 6 |
| 13 Settings plugins | `settings-plugins.png` | gated, added by Task 6 | Task 6 |
| 14 Setup identity | `setup-01-identity.png` | `current/setup-identity.png` | Task 7 |
| 14 Setup avatar and bio | `setup-02-avatar-bio.png` | `current/setup-profile.png` | Task 7 |
| 14 Setup theme | `setup-03-theme.png` | `current/setup-theme.png` | Task 7 |
| 14 Setup voice and video | `setup-04-voice-video.png` | `current/setup-voice-video.png` | Task 7 |
| 14 Setup network and privacy | `setup-05-network.png` | `current/setup-network.png` | Task 7 |
| 14 Setup plugins | `setup-06-plugins.png` | gated, added by Task 7 | Task 7 |
| 14 Setup review | `setup-07-review.png` | `current/setup-review.png` | Task 7 |
| 15 Network map | `network-map.png` | `current/network-map.png` | Task 10 |
| 16 Utility invite | `utility-invite.png` | `current/invite.png` | Task 11 |
| 16 Utility search | `utility-search.png` | `current/search.png` | Task 11 |
| 16 Utility diagnostics | `utility-diagnostics.png` | `current/diagnostics.png` | Task 11 |
| 16 Utility empty | `utility-empty.png` | `current/empty.png` | Task 11 |
| 16 Utility theme picker | `utility-theme.png` | `current/theme-picker.png` | Task 11 |
| 16 Utility attachment | `utility-attachment.png` | none | Task 11 |
| 16 Utility tray | `utility-tray.png` | daemon-side, reference only | Task 11 |
| 17 Components board | `components-board.png` | n/a | reference |
| 17 TUI board | `tui-board.png` | n/a | reference |
| 18 Camera grid sketch | `video-camera-grid.png` | none | Task 9 |
| 18 Screen share sketch | `video-screen-share.png` | none | Task 9 |
| 18 Source picker sketch | `video-source-picker.png` | gated, added by Task 9 | Task 9 |
| 19 Startup compact | `startup-compact.png` | startup screenshots | Task 12 |
| 19 Startup details | `startup-details.png` | startup screenshots | Task 12 |
| 19 Startup failure | `startup-failure.png` | startup screenshots | Task 12 |
| 19 Startup slow sync | `startup-slow.png` | startup screenshots | Task 12 |
| 20 Icon buttons | `icon-buttons.png` | `current/main-chat.png` | Task 12 |

## Main chat, 10

Task 8 first pass landed: `[dms]`, the status peer count and local author, the
`[>] send` label with an accessible name, and the local presence mark. Still
open: the compact find field and the guild tab and sidebar rows.

- Top bar: add `[dms]` at the right and make `find:` compact beside it. The
  current bar has a wide find field and no `[dms]`.
- Sidebar: the commune has no DM section. Add the design's categories,
  `! announcements [N]`, `~ voice` and `? forum [m]` rows. The design's sample
  names are not copy; keep the real channel names.
- Guild tabs: keep the count badges and the `[+]`, `[>] join`, `[i] invite`
  actions. The selected tab stays reverse video.
- Composer: the send control is `[>] send`, not `[x] send`.
- Member panel: the current user row shows `-` while the card says online.
  Use `*` for online, `~` for away, `!` for DND and `-` for offline.
- Status bar: add the peer count and the current author at the right, in the
  design's `net:online | N peers | commune:... | # channel` shape and `@name`.
- Expert frame: one connection block with `connection`, `trust signed · key
  epoch N` and `transport direct`.
- Sizes: 1180x760, 900x600, 760x480 and 320x240.

## DMs, 11

- Direct messages leave the commune sidebar and open in a second window
  (Tasks 3-5). The commune keeps only the `[dms]` entry point.
- The DM window has the design's conversation list, transcript and profile
  panel. Its list is `conversations`, with unread badges and `* peer` rows.
- The header is `ovvc // dms`, the transcript header names the peer and
  presence, and the profile panel shows presence and media.
- The board's separate-window recommendation is the chosen behaviour.
- Task 8 added the DM composer, send routing and status bar. The design's
  search and call controls are still open: search needs a DM-specific query and
  call needs a verified one-to-one voice path on a DM channel. Opening a DM
  from a profile still selects it in the commune as a transitional path.

## Voice, 12 and 18

Task 9 first pass landed: the camera grid with initials fallback, the share
stage, the participant strip and the gated source picker. Still open: the
design's control labels (`[mic]`, `[deafen]`, `[ptt]`, `[grid]`, `[stage]`,
`[fullscreen]`), exact tile spacing and source enumeration.

- Joined: the control row carries mute, deafen, PTT, camera, share, grid,
  stage, fullscreen and leave. The current row has mute, deafen, PTT, camera
  and screen, and no grid, stage or fullscreen.
- Add the participant strip and the camera grid from the sketch. Each tile
  shows the initials fallback or the real frame, and the speaking, muted,
  camera-off and `[you]` states.
- Add the share stage and the paused/resume state from the sketch. The source
  picker is built behind `unbacked-ui`; its `share source title`, `[x]` and
  `[display]` text nodes stay empty.
- Keep the topology, link and E2EE lines. The expert frame gets the one
  connection block.

## Settings, 13

Task 6 first pass landed: the tab bar is now `[U] user`, `[V] v2`,
`[N] network`, `[P] preferences` and `[X] plugins` in a design-review build,
the four headers match the design, and the unbacked control rows are
feature-only. Still open: the daemon and data expert rows, the exact row order
and spacing on each tab, and the settings focus walk.

- Tabs: `[U] user`, `[V] v2`, `[N] network`, `[P] preferences`, `[X] plugins`.
  The current tab label is `[V] voice`, and plugins is absent.
- User: avatar with `[ change ]` (gated), display name, pronouns (advanced),
  bio, presence, connection (advanced), theme (advanced), notifications
  (advanced), media key epoch (expert), relay state (expert), diagnostics
  (expert), plugin permissions (expert, gated).
- V2: input and output devices, camera state and `[ choose ]` (gated),
  push-to-talk, noise suppression (gated), video quality (gated), E2EE epoch,
  relay state, media key (read only), call topology.
- Network: status, daemon and data (expert), listen, dial, mDNS (check the
  backend before showing a toggle), peers and refresh, diagnostics, listen
  addresses and peer rows. Relay-only and hide-my-IP are gated. The backed
  relay address stays available in expert instead of those two controls.
- Preferences: desktop notifications, DND, quiet hours, theme, member panel
  default. Density and copy level are gated.
- Plugins: whole tab gated behind `unbacked-ui`. No fake installed list.
- The design's `not implemented` tags may appear only in an `unbacked-ui`
  build. A default release build shows neither the control nor the words.

## Setup, 14

Task 7 first pass landed: the visible order is identity, avatar and bio, theme,
voice and video, network and privacy, review, with plugins between network and
review only in a design-review build. The commune step is gone from the flow
and the empty state creates or joins the first commune. Still open: the exact
theme preview copy, the presence row, the review row values and the step
spacing.

- Step order: identity, avatar and bio, theme, voice and video, network and
  privacy, plugins, review. The current flow inserts a commune step and has no
  plugins step.
- Identity: display name, optional pronouns and the read-only key.
- Avatar and bio: `[ choose an avatar ]` is gated, `[ use initials ]` is
  backed, plus bio and links. The design keeps the initials fallback.
- Theme: nothing preselected. The current fixture preselects Phosphor; the
  step must start with no selection.
- Voice and video: input and output devices and PTT are backed. The camera
  choose, noise suppression and video quality are gated.
- Network and privacy: listen and dial, mDNS (if backed), presence visible,
  invite policy. Relay-only and hide-my-IP are gated.
- Plugins: whole step gated.
- Review: identity, avatar, theme, voice, network and plugins. The current
  review includes a commune row; the design does not.

## Network map, 15

Task 10 first pass landed: the header, the `swarms N` panel, this device, and
the design's four legend labels are visible and accessible; the canvas also
draws the direct and relayed legend. Still open: exact node geometry, link
latency labels and the relayed-link state.

- Compare headings, peer and swarm labels, empty and expert states. Keep the
  real peer data and add no control that cannot act.

## Utility, 16

Task 11 first pass landed: the invite copy, search hit, diagnostics classes,
empty state and four theme presets are asserted, and the invite code field has
an accessible name. Still open: the attachment view's visual parity and the
design's exact dialog geometry.

- Invite: the ready state, copy/create-another and the join path. The invite
  code multiline field has no accessible name; add one with a test.
- Search: the results list and hit states.
- Diagnostics: the error classes, log path and shutdown confirmation.
- Empty: the no-commune state.
- Theme picker: the four presets and the selected state.
- Attachment: download and open are backed. Inline preview ships only if it
  has a backend; otherwise gate it.
- Tray: the daemon's tray is reference only; the utility tray board is not a
  GUI screen in this pass.

## Startup loader, 19

Task 12 first pass landed: the stage names, details and failure actions are
asserted, and the painted stage rows now have accessible names. The 3 s tooltip
and 24 px icon target are pinned in `ovvc-egui-widgets`. Still open: the exact
status copy for every stage and the loader typography.

- Compact, details, failure and slow-sync states. Compare stage names,
  statuses, actions and the log panel. No placeholder strings.

## Icon buttons, 20

Task 12 pinned the 24 px target and the 3 s tooltip in the widget tests.

- 24 px targets, the bracket glyphs, the 3 s tooltip and the reverse-video
  primary button. The current icon button work is the baseline; compare each
  glyph and label.

## Intentional deletions

The live document's empty source-picker text nodes are deliberate. Keep
`share source title`, the close glyph and the display choice empty. Do not
restore them from the copy inventory or a previous design export.

## Release status, 2026-11-19

The default build and the `unbacked-ui` design-review build both compile and
pass the render suites (`55/55` and `53/53`). The workspace check, clippy with
`-D warnings` and the Windows cross-check are green. The real GUI was launched
against an isolated daemon and its main window was captured in
`target/design-preview/real-main.png`.

Deferred, not blocking the release gate:

- The DM window's search and call controls (no backed DM search or one-to-one
  call path in this pass).
- Video source enumeration, so the source picker stays a gated blank panel.
- The attachment view's visual parity, and the exact per-frame geometry and
  typography on the screens whose copy now matches.
- The real DM viewport was not captured on this compositing session; its
  content is render-tested and its code compiles.
- The startup stage status copy for states the current fixtures do not reach.

No default-build screen shows a gated control or a placeholder string.

The final self-review fixed a late direct-message reply crossing into another
open conversation and moved the top-bar find field to the design's compact
right-hand position. The avatar style is still the existing identicon; the
design frames show letter initials, so that cross-cutting choice is left for
the user to direct.

## Update, 2026-12-02

The deferred direct-message items are implemented on `feat/nat-and-dm-tasks`:

- The DM page is the primary surface in the main window. `[o] window` moves the
  same drawing into a second viewport; closing it returns to the page. A
  profile `[ message ]` opens the page without switching the commune.
- DM search has its own query, hits and transcript jump, kept apart from the
  commune search.
- A one-to-one call starts from the page (`[call]`), finds or creates the `call`
  voice channel in the direct guild, and joins through the same path as
  `VoiceJoin`. The page shows its own call bar, roster and media counters.
- A real two-daemon test proves both members land in the same channel with a
  live audio service.

The avatar default is the identicon, as the user directed; uploaded images
replace it per member. That closes the earlier "letter initials vs identicon"
question in favour of the identicon.

Still deferred, not blocking:

- The remaining per-frame geometry and typography differences listed above.
- The real DM viewport capture on this compositor; the page, window, search and
  call bar are render-tested and the call has a real two-daemon test.

The startup copy was checked against the live OpenPencil document on
2026-12-02 and aligned: the current-action line names the selected channel
(`syncing commune #general`) and appends the channel count only in the details
frame, and a stage that never ran because an earlier one failed reads
`not started` rather than `waiting`.

The DM call control is gated on the new `dm-call` daemon capability, and an
incoming direct call sets the conversation's call bar and raises a one-time
notice even when the page is closed.
