# GUI parity with the OpenPencil document

Status: proposed, 2026-11-19.

## Intent and why

The running `ovvc-gui` should match the live OpenPencil document in
`ovvc-design/Icon.fig` (`tab-1`) screen by screen. The document is the source of
truth, including the text that has been deleted from it. Where
`COPY-INVENTORY.md` or `GUI-UPDATES.md` still name a string that is gone from
the document, the document wins and the string stays deleted.

Some of the design covers features that have no backing in the daemon. Those
controls are not removed outright, because the design work needs them, but
they are compiled out of a normal build. One Cargo feature, `unbacked-ui`, is
off by default and switches them back on for design work. A release build must
not show a control without a real action and must not contain the words "not
implemented" anywhere in the UI.

Direct messages move to a second window, as the design board recommends, and
the commune window keeps only a `[dms]` entry point. The voice-video sketch
screens become real screens, because camera and screen capture are now backed
by the merged video pipeline.

## Goals

- Every backed screen matches the design's layout, copy, controls, states and
  detail levels at 1180x760, at narrow widths, and at 100, 125 and 150 percent
  scaling.
- The live document's text is authoritative. Empty or deleted text stays
  empty. No string is restored from the copy inventory because a table once
  listed it.
- Unbacked controls and their screens are gated at compile time behind
  `unbacked-ui`, which is off by default.
- Direct messages have a separate window with its own list, transcript and
  profile, and the commune has a `[dms]` entry point.
- The camera grid, share stage and source picker follow the sketch page. The
  source picker stays behind `unbacked-ui` until the daemon can enumerate
  sources.
- The terminal look stays exactly as it is: Hack or the theme's monospace
  family, reverse video, brackets, square corners, theme tokens only.

## Non-goals

- Pixel parity in the TUI. The TUI follows the same copy and detail rules, but
  the design's TUI board is reference material, not a target window.
- New backends. No plugin host, avatar upload, display or window enumeration,
  relay-only mode or hide-my-IP implementation in this pass.
- Daemon, IPC or policy changes beyond what a screen needs to read existing
  state.
- Publishing `ovvc-design` or adding it to the repository.

## Anti-goals

- A visible control without a backing action in a default build.
- A "not implemented", "coming soon", "TBD" or placeholder string in the UI.
- Re-adding text the user deleted from the design.
- A hardcoded colour or font size outside the theme tokens.
- A second visual language for the new windows.

## Constraints

- egui/eframe with the existing `ovvc-egui-widgets` primitives and
  `theme.toml`.
- The detail level is global. Simple and advanced hide raw connection, key and
  plugin detail. Expert shows one status block per screen, following the
  one-home rule.
- The existing render harness lays out frames without a window, so every
  screen and state must be drawable there.
- The workspace cross-check for `x86_64-pc-windows-msvc --all-targets` stays
  green.
- The default build must not enable `unbacked-ui`.

## Approaches considered

1. Diff-driven, screen by screen. Export each design frame, render the same
   state from the current GUI, list the differences in copy, geometry,
   controls and states, then fix each screen in the existing code. Keeps the
   tested behaviour and the current bridge. Shared widgets are extracted only
   where two screens need the same thing. Chosen.
2. Widgets first, then screens. Rebuild every shared widget from the design
   primitives before touching a screen. Cleaner long term, but every screen is
   in flux at once and parity is not visible until late.
3. Rewrite the UI shell from the design. Highest fidelity, but it discards the
   render, wiring and state tests that already cover the current screens and
   puts the working chat, call and startup paths at risk.

The diff-driven approach fits the document: most screens already exist and are
close, and the remaining differences are concrete. The two structural changes,
the DM window and the compile gate, are independent of the per-screen work and
can land first.

## Screen inventory

| Design page | Frames | Current state | Work |
| --- | --- | --- | --- |
| 10 Main chat | default, expert | Implemented, icon buttons and tooltips landed | Audit copy and geometry; expert connection block |
| 11 DMs | Ada, Ada expert, commune/DM board | Single-window DM view | Separate DM window, commune `[dms]` entry point |
| 12 Voice | joined, not joined, expert | Implemented with audio counters and video preview | Camera grid, share stage, source picker, expert block |
| 13 Settings | user, V2, network, preferences, plugins | Four tabs, no plugins | Add plugins behind `unbacked-ui`; audit four tabs |
| 14 Setup | identity, avatar/bio, theme, voice/video, network/privacy, plugins, review | Seven steps, different set | Align steps and order; gate avatar picking and plugins |
| 15 Network map | swarms and peers | Implemented | Audit layout, copy and detail levels |
| 16 Utility | invite, search, diagnostics, empty, theme picker, attachment, tray | Mostly implemented | Audit; attachment view is partial; tray is daemon-side |
| 17 Components and TUI | components board, TUI board | Widgets partially shared | Extract only what the parity work needs; TUI reference |
| 18 Voice-video sketch | camera grid, screen share, source picker | Not built | Build the screens; source picker gated |
| 19 Startup loader | compact, details, failure, TUI, slow sync | Implemented | Audit copy and states; no dead strings |
| 20 Icon buttons | buttons, tooltip | Implemented | Audit sizes, labels, 3 s tooltip |

## Backed and unbacked inventory

Backed today and allowed in a default build: communes and channels, the
transcript, replies, reactions, edits and deletes, search, invites and joins,
direct messages, attachments and downloads, voice audio and counters, camera
and screen capture frames, the camera grid and share stage, presence, typing,
notifications, the network map's real peer data, diagnostics, the empty state,
the theme picker, the startup loader and the icon buttons.

Unbacked and gated behind `unbacked-ui`: the plugins settings tab and the
plugins setup step, because there is no plugin host or manifest loader; avatar
picking, because the client shows identicons and initials only; relay-only and
hide-my-IP rows, which have no transport mode behind them; the video source
picker, because the daemon cannot enumerate displays or windows; and any
forum or thread control the audit finds without a backing op.

Partial and decided during the audit: the attachment view, where download is
backed and inline preview may not be, and the network map's per-peer detail.

## The compile gate

`crates/ovvc-gui/Cargo.toml` gains `unbacked-ui = ["ui"]`, default off. The
gate is compile time, not runtime: the control, its handler, its state rows
and its tests are all behind `#[cfg(feature = "unbacked-ui")]`, so a default
build contains neither the widget nor the string. Whole screens or tabs that
are entirely unbacked, such as plugins, are gated as a unit. A partially
backed screen keeps its backed rows and gates only the unbacked ones.

A default build must contain no placeholder or "not implemented" text. A
build with the feature on shows the design's real labels and any state it can
read, and still contains no such text. The feature is for design review and
wiring work, not for release.

## DM window

The commune keeps a `[dms]` entry point and no DM rows of its own. Opening it
shows a second viewport with the design's conversation list, transcript and
profile panel. The window has its own title, close control and remembered
size. The same bridge and daemon connection serve both windows, and replies
are routed by `RequestTag` so a DM reply cannot land in the commune window.
Closing the DM window leaves the commune running. Opening it again focuses the
existing window rather than creating a second one.

The draw code for the DM content lives in its own module and takes the shared
state, so the headless render harness can draw and test it without a real
viewport. Multi-viewport behaviour is tested in a real run on Linux and with
the Windows cross-check; the daemon and IPC are unchanged.

## Video sketch screens

The camera grid, participant strip, share stage and call controls follow the
sketch frames. Every backed element uses the real call and frame state. The
source picker is built to the sketch but compiled only with `unbacked-ui`,
because the daemon starts capture by source kind, not by a chosen display or
window. The empty text nodes in the source-picker sketch stay empty.

The sketch annotations themselves, such as "no video transport yet", are
design notes, not application copy, and do not appear in the app.

## Parity audit method

1. Export every design frame and its text nodes to a stable local set.
2. Add a parity render harness that drives the same states through
   `ovvc_gui::ui::draw` and saves a screenshot per frame.
3. Record a per-frame checklist: copy, geometry and spacing, controls, states,
   detail levels, focus order and tooltips.
4. Fix the screens in review batches, largest divergence first.

The audit is the first implementation step, and the checklist is the record of
what parity means for each frame. Copy changes that are not in the document
do not happen.

## Verification

- Render tests for every screen and state in the checklist, asserting the
  design's strings and controls are present and the removed or gated ones are
  absent.
- The default test run asserts the `unbacked-ui` elements are absent; a second
  run with `--features unbacked-ui` asserts they are present.
- Real run: open and close the DM window, use a call with camera and screen
  capture, and walk the startup loader's failure and slow paths.
- Visual comparison at 1180x760, a narrow width, and 100, 125 and 150 percent
  scaling.
- `cargo check` and `cargo clippy` for the workspace, the Windows cross-check,
  and the existing end-to-end paths.

## Order of work

1. Parity harness, design exports and the divergence checklist.
2. The `unbacked-ui` feature, the unbacked inventory and the absence tests.
3. The separate DM window and the commune `[dms]` entry point.
4. Settings and setup parity, including the gated plugins and avatar controls.
5. Main chat, DM, voice, network map and utility screen parity.
6. Camera grid, share stage and the gated source picker.
7. Startup loader and icon button parity checks.
8. Release sweep: no dead controls, no placeholder text, both feature sets,
   Windows check, real runs.

## What is left to the builder

- The exact per-frame deltas that the audit produces.
- Which shared widgets are worth extracting, decided when a second screen
  needs them.
- Whether the attachment preview is backed enough to ship or is gated with the
  other partial features.
