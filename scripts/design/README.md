# OpenPencil ↔ app pixel match

The OpenPencil document is expected to mirror the running UI, not merely
resemble it. With the same seeded data and the same resolution, the exported
design frame and the app screenshot must match **at least 99% of pixels**
(`AE / (width * height) <= 0.01`).

## Canonical frames

Use the render harness's deterministic states. Each screenshot in
`target/design-preview/current/` has a matching `.txt` visible-text tree that
lists the exact strings, names and timestamps to seed into OpenPencil.

| Frame | Resolution | Seeded content |
| --- | --- | --- |
| `main-chat.png` | 1180×760 | commune `The Guild`, `#general`, the seeded members, the fixed transcript and timestamps |
| `settings-profile.png` | 1180×760 | `you` / `commune` tabs, profile rows, simple level |
| `settings-appearance-1280x800.png` | 1280×800 | appearance tab, theme/density/motion/scale, contextual preview |
| `settings-profile-1920x1080.png` | 1920×1080 | the same state at the large viewport |
| `errors.png` | 1180×760 | footer `Errors, 2 open`, the two seeded codes and the selected detail |
| `voice-camera-grid.png` | 1180×760 | the two-member tile grid and captions |
| `voice-share-stage.png` | 1180×760 | the share stage and `[sharing]` |

The design frame and the screenshot must be the **same crop**: window content
only, no OS title bar, no desktop background, no shadow. A one-pixel size
difference fails before the comparison starts.

## GPU fix (run both sides with it)

Use the software Vulkan ICD so the app and the design export rasterize the same
way regardless of the host GPU:

```sh
export VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json
export WGPU_BACKEND=vulkan
export LIBGL_ALWAYS_SOFTWARE=1
```

This is the same fix the real-display e2e script sets. Launch OpenPencil from a
shell with that environment if it uses the GPU backend; otherwise its
rasterization can differ from the app and fail the 99% gate for reasons that
are not layout. The kittest render harness is deterministic on its own, but a
real-window screenshot must use the same ICD.

## Produce the app screenshot

```sh
VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json \
WGPU_BACKEND=vulkan LIBGL_ALWAYS_SOFTWARE=1 \
CARGO_TARGET_DIR=/tmp/ovvc-manual-target \
  cargo test -p ovvc-gui --locked --test render parity_screenshots_are_written
```

The files land in `target/design-preview/current/`.

## Export the design

In OpenPencil, open the OVVC document, select the frame with the same name and
state, and export it at the table's resolution. Do not scale after export.

## Compare

```sh
scripts/design/pixel-match.sh \
  target/design-preview/current/settings-appearance-1280x800.png \
  /path/to/openpencil-export.png \
  --diff /tmp/ovvc-settings-appearance.diff.png
```

Exit 0 means the frame is at or above 99%. The diff image marks every differing
pixel; use it to correct geometry, colour tokens, font weights and spacing
rather than nudging the threshold.

## Why 99%

The app and the design must share the same font, palette tokens, row heights,
padding and crop. A lower bar hides layout drift. If a difference is only text
antialiasing, fix the font/weight/size first; do not waive the check.

## Before you compare

The OpenPencil desktop app must be running with the OVVC document open. This
script only compares two images; it cannot start the app or open a document.
