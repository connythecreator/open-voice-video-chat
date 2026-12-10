# UI end-to-end driver

A Selenium-like driver for the **ovvc-gui** window. It drives the real egui
application through the OS accessibility stack, with real X11 mouse clicks and
screenshot checks. It does not use Selenium or Appium: neither understands
egui. The equivalent interface is AccessKit, which egui publishes over AT-SPI.

## Why this works

- `eframe` is built with the `accesskit` feature, so `accesskit_winit` and
  `accesskit_unix` publish the egui widget tree to AT-SPI.
- Custom-painted terminal controls (`[>] join`, `[i] invite`, channel rows,
  etc.) declare `Role::Button`, so they expose a name, a rectangle and a click
  action to AT-SPI.
- The driver selects nodes by their accessible name, reads their desktop
  rectangle, and sends a real pointer click with `xdotool`.
- Checks are accessibility assertions plus PNG and pixel comparisons.

## Requirements

- `python3-pyatspi` (system package; the driver imports `pyatspi`)
- `xdotool`, ImageMagick (`import`, `convert`, `compare`, `identify`)
- `Xvfb` for isolated runs, plus a software Vulkan ICD (`lvp_icd.json`) when the
  host has no usable GPU path under Xvfb
- An `ovvc-gui` binary built with default features (`desktop`, which now pulls
  `accesskit`)

## Quick start

Build the binary once:

```sh
CARGO_TARGET_DIR=/home/conleth/.cache/ovvc-ui-target cargo build -p ovvc-gui
```

Run a scenario in an isolated private D-Bus session and virtual display:

```sh
dbus-run-session -- python3 scripts/ui-atspi-e2e.py --isolated \
  --app /home/conleth/.cache/ovvc-ui-target/debug/ovvc-gui \
  --scenario scripts/ui-e2e/load-details.json \
  --out target/ui-e2e/load-details
```

The scenarios here need no daemon and join no call: the isolated app runs with
`--no-spawn-daemon`, so there is no microphone or audio use.

## Manual use

```sh
# Print every accessible label in the live window.
python3 scripts/ui-atspi-e2e.py --isolated --app <bin> --dump

# Inspect one node: role, rectangle, actions.
python3 scripts/ui-atspi-e2e.py --isolated --app <bin> --inspect '[i] details'

# Click and type by hand.
python3 scripts/ui-atspi-e2e.py --isolated --app <bin> --click '[i] details'
python3 scripts/ui-atspi-e2e.py --isolated --app <bin> --type 'hello'
```

`--attach` uses the current `DISPLAY` / session bus instead of Xvfb. This
requires the desktop's AT-SPI bus to be running (for GNOME, normally
`org.gnome.desktop.interface toolkit-accessibility true`).

## Scenario format

A scenario is a JSON array of steps:

```json
[
  {"action": "wait", "seconds": 1.0},
  {"action": "assert_visible", "label": "[i] details"},
  {"action": "assert_absent", "label": "cancelled"},
  {"action": "click", "label": "[i] details"},
  {"action": "type", "text": "hello"},
  {"action": "screenshot", "name": "after-details"},
  {"action": "assert_pixel", "image": "after-details", "x": 12, "y": 12, "hex": "#0c110d", "tolerance": 10},
  {"action": "assert_changed", "from": "before", "to": "after", "min": 100},
  {"action": "assert_unchanged", "from": "still-a", "to": "still-b", "max": 0}
]
```

- `label` is a case-insensitive substring of the accessible name or value.
- `click` sends a real pointer click at the node's centre.
- `type` focuses the `ovvc` window and types with `xdotool`.
- `assert_changed` accepts a window-size change as a change (for example the
  loading surface growing from 380x244 to 560x448 when details open).
- Screenshots are captured from the app window, not the root, so they are the
  real 380x244 / 560x448 / 1180x760 surfaces.

## Isolation details

`--isolated` starts Xvfb, starts `at-spi-bus-launcher`, and launches the app
with a temporary `OVVC_DATA_DIR` and `OVVC_SOCKET`. It also clears
`WAYLAND_DISPLAY` and sets `WINIT_UNIX_BACKEND=x11`: winit prefers Wayland when
`WAYLAND_DISPLAY` is set, which would put the window on the real desktop and
make `xdotool` and screenshots target the wrong server.

Run the whole thing under `dbus-run-session` (or on a host with no session bus,
the driver re-execs itself under one) so the accessibility registry is private.

## Current scenarios

- `load-details.json`: asserts the loading controls, clicks `[i] details`, and
  verifies the surface grew and changed.
- `open-commune.json`: waits for the still-syncing phase, clicks
  `[>] open offline`, and verifies the main window opened at 1180x760.

## Adding controls

Any custom-painted control must set the role and label:

```rust
ui.ctx().accesskit_node_builder(response.id, |node| {
    node.set_role(egui::accesskit::Role::Button);
    node.set_label("...");
});
```

The `render.rs` test `custom_painted_buttons_expose_the_button_role` guards the
existing controls. A new control without a role will pass a screenshot test but
will be invisible to this driver and to screen readers.
