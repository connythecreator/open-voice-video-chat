# Manual test build

A release build of the current `main` that you can drive by hand. Nothing is
installed and no remote is touched.

## Build and run

`cargo run` from the repository root launches the GUI. It builds the multi-call
`ovvc` binary, which also runs the daemon, terminal client, CLI and IRC gateway
as `ovvc daemon`, `ovvc tui`, `ovvc <command>` and `ovvc irc`. A bare
`cargo build` or `cargo test` at the root acts on that binary; add
`--workspace` for the rest.

```sh
scripts/dev-run.sh build      # one release `ovvc` plus entry-point symlinks
scripts/dev-run.sh solo       # daemon + GUI, fresh profile, guild "demo"
scripts/dev-run.sh solo --no-gui
scripts/dev-run.sh pair       # A and B joined over loopback, both live
scripts/dev-run.sh status
scripts/dev-run.sh stop
```

`OVVC_DEV_BUILD` overrides the binary directory. `OVVC_DEV_PORT` changes the
pair port (default 43210). Everything lives in `/tmp/ovvc-dev/` (gitignored).

`pair` leaves two FIFOs, so you can type as either peer and watch the other:

```sh
echo 'hello from A' > /tmp/ovvc-dev/pair/a.stdin
tail -f /tmp/ovvc-dev/pair/b/chat.log
```

`OVVC_NET_ALLOW_LOCAL=1` is set by the script because loopback dialing is
refused by default.

## Desktop icon, name and tray (debug builds)

A debug window has the icon compiled in, but Wayland ignores `_NET_WM_ICON` and
looks the app up in the installed desktop entries. Install the entry and the
hicolor icons once per binary path:

```sh
scripts/install-desktop.sh                      # target/debug/ovvc
scripts/install-desktop.sh target/debug/ovvc-gui
scripts/install-desktop.sh --uninstall
```

The window sets app id `ovvc`; `packaging/ovvc.desktop` declares
`StartupWMClass=ovvc-gui`, so the dock, task manager and icon lookup match on
both Wayland (app id `ovvc` finds `ovvc.desktop`) and X11 (the window class is
`ovvc-gui`). The same file is what the AppImage ships.

The process names are `ovvc` for the window and `ovvc-daemon` for the daemon
(`/proc/<pid>/comm`), so a task manager or resource pane lists the app rather
than a build path. The tray is the daemon's StatusNotifierItem; it needs a
StatusNotifier host. GNOME's stock shell needs
`gnome-shell-extension-appindicator` for it to display.

## What to test, in order

### 1. Basic chat and history
`solo`, send from the composer, then `history demo general` in the CLI. Both
should agree. Restart the GUI; history persists.

### 2. Two peers
`pair`. Both histories must contain "from A" and "from B". Type into
`a.stdin`; it must appear in `b/chat.log` within a second or two. Kill A
(`scripts/dev-run.sh stop`), send from B; start `pair` again and confirm B's
message syncs.

### 3. Admission
Create a guild in A, mint an invite, join from B. Then, as A:

```sh
ovvc --data-dir /tmp/ovvc-dev/pair/a/data guild adopt-roster demo
```

A stranger who knows the guild id must now be refused. The capability line in
`doctor` should say `membership-auth: roster-v3` rather than `legacy`.

### 4. Roles
Settings → Roles (only visible when roles exist or you may manage them).
Create a role, assign it to the other member, then edit `@everyone` and remove
`send messages`. The other member's next send must be refused with
`permission denied: send messages`, and the role chips must show their roles.

### 5. Moderation
The GUI has no moderation controls yet; use the CLI/ops through the daemon only
if you have a build that exposes them. Expected semantics: kick removes the
member from the roster; ban refuses their content until `until` (or forever);
timeout refuses content before the deadline but still allows reading; purge
hides the message from search and leaves a visible tombstone.

### 6. Threads
Hover a message → `[>] thread`. The thread opens in the transcript with
`in #general / re …` in the header. Post in it; the sidebar must **not** list
the thread as a channel, the parent message shows `>>N`, and a search hit inside
the thread must open the thread.

### 7. Channel visibility (the `/ovvc/4` change)
Remove `view channel` from `@everyone` for one channel. The other member's
client must show `-- channel not visible --`, not an empty transcript, and the
channel must leave their sidebar. Re-grant the bit; the channel must come back
without a restart.

### 8. Search, read state, attachments
Search for a word in history; open a hit. Mark a channel read and confirm the
unread marker clears. Upload an attachment; it must upload once and download
back byte-identical. An attachment only referenced from a channel you cannot
view must report "not available to you", not "missing".

### 9. Appearance
Settings → Preferences: theme presets (eight), text scale 100/125/150/200,
increased contrast, density compact/comfortable/spacious, reduced motion and
the three animation levels. Reduced motion must stop the loader and remove
transitions; restart the app and the choice must persist. At 200% in a
760×480 logical window nothing may overlap.

### 10. IRC gateway (optional)
Mint a token file, write an `irc.toml`, start `ovvc-irc` on loopback, and join
`#general` with an IRC client. Posting there must appear as your signed message;
a channel you cannot read must return `403`.

## Known limits in this build

- No moderation UI, no plugin UI, no emoji/stickers.
- Plugins may react and notify only; a `/command` cannot post text.
- Post-quantum signatures are hybrid on new events with a legacy read path, but
  the PQ key is not yet bound to the author identity — do not claim PQ
  authenticity.
- Threads are not in the sidebar by design; they hang off messages.
- Three-machine, distro matrix, real capture and a signed release are unproven.
