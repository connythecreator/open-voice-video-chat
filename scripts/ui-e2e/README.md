# UI end-to-end driver

A Selenium-like driver for the **ovvc-gui** window. It drives the real egui
application through the OS accessibility stack, with real X11 pointer clicks and
screenshot checks. It does not use Selenium or Appium: neither understands
egui. The equivalent interface is AccessKit, which egui publishes over AT-SPI.

## The real-display proof is the accepted proof

`--real` is the accepted GUI proof. It runs on the user's actual display
(`DISPLAY=:0`), launches a real daemon, seeds a dedicated data directory, and
opens a maximised window that a human can see. Screenshots, geometry and a JSON
summary are written under `/tmp/opencode/ui-e2e-real/` by default.

`--isolated` runs Xvfb with a private D-Bus session and `--no-spawn-daemon`.
It is **CI-only** and must not be claimed as the user's real-screen proof.

## One command

```sh
scripts/ui-e2e/run-real.sh                  # every scenario
scripts/ui-e2e/run-real.sh --no-peer        # without the second member/DM
scripts/ui-e2e/run-real.sh --scenario scripts/ui-e2e/chat.json
```

The wrapper records and temporarily disables desktop sounds and the X bell,
turns on `org.gnome.desktop.interface toolkit-accessibility`, runs the driver,
and restores the exact original values on exit (including on failure):

- `org.gnome.desktop.sound input-feedback-sounds`
- `org.gnome.desktop.sound event-sounds`
- `org.gnome.desktop.wm.preferences audible-bell`
- `xset b` (bell on/off)

The originals are written to `$OUT/sound-before.json`; the restored values are
written to `$OUT/sound-restored.json` and `$OUT/sound-restored-external.json`.
Seeded daemons never receive `--notify`, and the GUI only ever attaches to the
seeded data directory, never the user's `~/.local/share/ovvc`.

Requirements: `python3-pyatspi`, `xdotool`, `wmctrl`, `xprop`, ImageMagick
(`import`, `convert`, `compare`, `identify`), and a GNOME/Wayland session with
XWayland on `:0`.

## What `--real` does

1. Records the pointer (`xdotool getmouselocation`), the active workspace, the
   `xrandr --query` outputs and the per-monitor work areas
   (`_GTK_WORKAREAS_D0`). Nothing is hard-coded to 1920x1080.
2. Creates `session/a` (data, config, HOME, daemon socket) and, unless
   `--no-peer`, `session/b`. It writes `[audio] backend = "null"` so a call uses
   the test-tone backend and never the real microphone.
3. Seeds `E2E Commune`, `#general`, `#random`, `#Voice Lab`, a profile and
   messages through the real daemon/CLI. With a peer it creates a second
   identity, invites it over a loopback multiaddr, syncs, creates a DM, and
   sends a message from each side.
4. Launches the GUI as an X11 client (`WINIT_UNIX_BACKEND=x11`,
   `XDG_SESSION_TYPE=x11`, `WAYLAND_DISPLAY` cleared) on `DISPLAY=:0`.
5. Waits for the load surface to grow into the main window, records where it
   actually opened and on which workspace, then moves it onto the intended
   output and maximises it with `wmctrl`.
6. Asserts the maximised window fills one output's work area, allows the WM
   title-bar decoration, and fails if the window straddles two outputs.
7. Finds the app by **PID** (`Accessible.get_process_id()`), not by a shared
   name, so another `ovvc` instance cannot be driven by mistake.

## Assertions

Scenario steps are JSON objects. Existing actions are kept; real mode adds:

- `assert_window` - maximised window fills one monitor's work area, or an
  explicit geometry; window state must say `MAXIMIZED_HORZ/VERT`.
- `assert_regions` - named nodes are inside a named region.
- `assert_within_window` - one node is fully inside the window.
- `assert_no_overlap` - two named nodes do not intersect.
- `assert_no_overflow` - the named region/window has no horizontal scrollbar
  and no child rect beyond the right edge; vertical scroll can be allowed
  explicitly for a transcript. AT-SPI extents are used, never guesses.
- `assert_no_duplicate_text` - the same non-trivial label may not appear twice
  in the settings content (tab bar and page heading excluded).
- `assert_forbidden` - visible text must not match a list of patterns.
- `assert_visible`, `assert_absent`, `assert_text`, `assert_pixel`,
  `assert_changed`, `assert_unchanged` (extended from the original driver).
- `assert_x_window` - an X11 window exists with a title and minimum size (used
  for the detached DM window, which has no AT-SPI frame).
- `settings_tour` - visits every tab by its accessible name, checks the page
  heading changes, the personal/commune split and divider gap, no duplicate
  text, no filesystem paths, no bracket pseudo-icons, the contextual
  "now editing" rail changes with real hover, previews render, the level
  control is one slider plus its labels, and compact-mode tabs keep their
  names. Data comes from `scripts/ui-e2e/settings.json`.
- `errors_probe` - triggers an invalid invite, then exercises the `Errors`
  footer/dialog when it exists; otherwise reports `pending-error-dialog` and
  captures the current prose strip for the report.

Every step takes a window screenshot; a full-screen capture is attempted once
per scenario. On this GNOME/Wayland session `import -window root` and
`ffmpeg x11grab` both read a black XWayland root (`mean=0.00001`), so the
driver records `root-screen.png` plus `root-screen-unavailable.txt` with the
exact error. Window screenshots are the visual proof; geometry proves the
monitor placement.

## Input discipline

The pilot never clicks static text or sends keys to an unfocused window:

- `click` only accepts a node whose role is interactive (button, check box,
  entry, slider, tab, ...) or that exposes a click action. A label that shares
  a name with a button resolves to the **button**.
- `click_entry` chooses a text field, clicks the same rectangle again if
  AT-SPI focus did not land, and refuses to type unless the entry reports
  `STATE_FOCUSED`.
- Typing is chunked with a real delay and re-focuses the window before each
  chunk; it verifies `_NET_ACTIVE_WINDOW` is the ovvc window at every step.
- Keyboard events are limited to keys the app binds (`Escape`, `Return`,
  arrows, `F8`, `BackSpace`, `Ctrl+A` for clearing a text field). `Escape` is
  only sent after the window is active.
- The settings rail is changed with **hover**, not a dead click, because the
  row is a label and the contextual rail follows pointer hover.
- Before typing, the harness switches to the workspace the window opened on
  and re-focuses it, so keys never land on the terminal or another app.

## Scenarios

- `chat.json` - send a message with a real click and typing, see it in the
  transcript, open the member panel, switch channel, no overflow/overlap.
- `settings-tour.json` - the settings tour described above.
- `search.json` - real find-box search, results, no overflow.
- `invite.json` - invite dialog, no overflow/overlap, close.
- `diagnostics.json` - expert level reveals diagnostics, open it, no overflow,
  return to settings.
- `network-map.json` - open the peer map, no overflow, return.
- `dm.json` - DM page, detached DM window (X11 geometry/screenshot; AT-SPI
  frame gap reported), return to the main window.
- `voice-call.json` - join `#Voice Lab` with the null/test-tone daemon, verify
  the call panel, tiles, mute round-trip, no overflow/overlap, leave.
- `errors.json` - deterministic invalid invite; error footer/dialog checks.
- `onboarding.json` - empty data dir and empty HOME, every setup step, no
  overflow.

Legacy scenarios (`load-details.json`, `open-commune.json`,
`reduced-static.json`) remain for the isolated CI path.

## Isolated CI mode

```sh
dbus-run-session -- python3 scripts/ui-atspi-e2e.py --isolated \
  --app /path/to/ovvc \
  --scenario scripts/ui-e2e/load-details.json \
  --out target/ui-e2e/load-details
```

The isolated mode starts Xvfb and `at-spi-bus-launcher`, clears
`WAYLAND_DISPLAY`, and runs the app with `--no-spawn-daemon`. It is useful for
the loading surface and the offline gate, and it is not the real-screen proof.

## Manual use

```sh
# Print every accessible label in the live window.
python3 scripts/ui-atspi-e2e.py --attach --pid <pid> --dump

# Inspect one node: role, rectangle, actions.
python3 scripts/ui-atspi-e2e.py --attach --pid <pid> --inspect '[i] details'

# Click and type by hand.
python3 scripts/ui-atspi-e2e.py --attach --pid <pid> --click '[i] details'
```

## Adding controls

Any custom-painted control must set the role and label:

```rust
ui.ctx().accesskit_node_builder(response.id, |node| {
    node.set_role(egui::accesskit::Role::Button);
    node.set_label("...");
});
```

The `render.rs` test `custom_painted_buttons_expose_the_button_role` guards the
existing controls. A control without a role passes a screenshot test but is
invisible to this driver and to screen readers.
