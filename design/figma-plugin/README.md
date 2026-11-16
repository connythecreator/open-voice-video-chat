# ovvc Figma development plugin

This plugin builds an editable Figma design source for the current ovvc GUI. It reads the palette, type scale, layout constants and copy strings from the repository at build time. It does not use the network, external images or a Figma account integration.

## What it builds

Seven named pages in a fresh blank Figma Design file.

1. `ovvc / 00 Cover` has the product name, version, date, one-line description, design constraints, palette swatches and a note that copy is editable.
2. `ovvc / 01 Tokens` has the four built-in themes side by side, every colour as a named paint style, text style specimens, spacing, radii, strokes and layout notes.
3. `ovvc / 02 Components` has buttons, icon buttons, inputs, composer, tabs, commune and DM rows, channel rows, message rows, member rows, a voice tile, a call bar, tooltip, toast, modal, context menu, tray menu, status bar, empty states, error entries, attachment and reaction chips, search hit and the eight loader states.
4. `ovvc / 03 Screens` has twelve screens at 1180 x 760, the real default window size.
5. `ovvc / 04 Voice and topology` has the two-plane diagram, the star hub, the direct 1-to-1 call and the server-supported commune, with editable notes on pairwise keys and hub election.
6. `ovvc / 05 Loading and motion` has the eight 3 x 3 masks, the 140 ms cadence, active and trail colours, and where the loader appears.
7. `ovvc / 06 Copy inventory and handoff` has the visible GUI strings with screen, source, current text and a blank user-change column, plus keyboard, focus, contrast and wiring notes.

All labels are real text layers. Palette colours are paint styles named `ovvc/<theme>/colors.<field>`. Type sizes are text styles named `ovvc/type/<name>`. The loader and icons are shapes, not images.

Components and page positions use an 8 px grid. The screen shell keeps the real window constants 34, 22, 216, 186 and 1180 x 760, so those are not rounded to the grid.

## Run it

1. Open Figma and create a new blank Design file. Do not run it in an existing working file.
2. Open the Figma menu, then `Plugins > Development > Import plugin from manifest...`.
3. Select `design/figma-plugin/manifest.json` in this repository.
4. Run `Plugins > Development > ovvc design source`.
5. Wait for the build to finish. The plugin switches to the cover page and closes with a summary.

In the browser client the menu path is under `Quick actions > Plugins > Development`. The manifest is the same file.

If any page whose name starts with `ovvc / ` already exists, the plugin stops without changing the file. Use a fresh file or duplicate the file first.

## Fonts

The plugin queries available fonts and prefers a monospace family. The preference order starts with Hack, which is the actual egui default face, then JetBrains Mono, IBM Plex Mono, Roboto Mono and other monospace families. Incidental labels use Inter or the closest available sans. Every chosen font is loaded before any characters are written.

Figma cloud fonts can differ from the fonts installed on this machine. The plugin falls back to an available family when a preferred family is missing. The cover and token page record the requested monospace family and the fact that egui uses Hack.

## Starter plan limit

Figma Starter files are limited to three pages. The plugin reuses the blank first page as the cover, creates the Tokens and Components pages, then stacks the remaining four sections as named frames on the last available page when page creation fails. It reports this in the closing notification. A Professional or higher plan gives all seven real pages. The fallback keeps every section editable, it only changes the page structure.

## Editing and re-running

Edit the Figma file directly. Text layers, component variants, paint styles and text styles are all live. The `Copy TBD` tags mark sample content or extensions, not final wording.

Re-running the plugin in the same file is refused because the `ovvc / ` pages exist. Duplicate the file, delete the `ovvc / ` pages in the duplicate, or start from a fresh blank file. The plugin never overwrites an existing `ovvc / ` page.

## Validation status

`node --check code.js` passes and `jq` parses `manifest.json`. The plugin was also run against a lightweight mock Figma API to catch runtime errors, including the Starter fallback. It was not run in Figma in this session because Figma is not installed here. See `design/FIGMA.local.md` for the research findings, the exact API limits, and the direct Figma MCP route that would need your authorization.

## Files

- `manifest.json` is the development manifest.
- `code.js` is the plugin.
- `README.md` is this file.
- `../tokens.json` is the machine-readable token source with provenance.
- `../COPY-INVENTORY.md` is the exhaustive copy table.
- `../preview.html` is the offline visual check.
- `../FIGMA.local.md` is the research and handoff note.
