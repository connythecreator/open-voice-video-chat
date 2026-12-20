# Packaging and release

This document describes how to build, install and sign an OVVC release on
Linux. It is distribution-agnostic: the artifacts are plain binaries, a
systemd user unit and a freedesktop desktop entry. No distribution package
format is produced in this tree.

The workspace version is `0.5.0-alpha.1`. Do not bump it to `1.0.0` until the
release gate in [RELEASE-0.5.md](RELEASE-0.5.md) passes.

## Binaries

A normal release build produces one multi-call binary in `target/release`:

| Binary | Crate | Purpose |
| --- | --- | --- |
| `ovvc` | `ovvc` | The window, terminal client, daemon, CLI and IRC gateway in one file |

The optional `ovvc-server` relay and the `ovvc-sdk` client library live in
their own sibling repositories and are not built from this tree.

```sh
cargo build --release --locked
```

The installed names `ovvc-gui`, `ovvc-daemon`, `ovvc-tui`, `ovvc-irc` and
`ovvc-cli` are symlinks to `ovvc`. The binary reads `argv[0]`, so a script,
systemd unit or desktop entry that execs one of them behaves exactly as before.
The first word works too: `ovvc daemon --online`, `ovvc tui`, `ovvc irc`,
`ovvc cli <command>`, and a plain `ovvc <command>` for the CLI.

The window is compiled in by default. A headless build drops the graphics
stack:

```sh
cargo build --release --locked -p ovvc --no-default-features \
    --features cli,daemon,tui,irc
```

The default build compiles the V4L2 camera (`v4l2`), which needs `clang`,
`libclang` and the kernel headers. Drop it with
`--no-default-features --features all` on a build host that has no libclang.
Screen capture does not need it. The default Linux daemon carries the
runtime-loaded ALSA backend; the Windows daemon carries WASAPI. Native PipeWire
audio is a separate opt-in (`--features pipewire`): it links `libpipewire` at
build and run time, while the ALSA backend is compiled on Linux by default and
loaded from `libasound` at run time.

`CARGO_TARGET_DIR` is respected by the build scripts and by Cargo itself.

### Static musl (headless)

The daemon, CLI and TUI can be linked statically for
`x86_64-unknown-linux-musl`, so they run on any Linux userland without a glibc
dependency.

```sh
sudo apt-get install musl-tools        # Debian or Ubuntu
# apk add build-base                   # Alpine
# sudo pacman -S musl                  # Arch
rustup target add x86_64-unknown-linux-musl

scripts/build-musl.sh
```

The script checks the Rust target and the musl C compiler before building. If
either is missing it stops and prints the install command; it does not assume
the target is present. It builds with `--locked`, honours `CARGO_TARGET_DIR`,
and copies the multi-call binary and the relay to `dist/musl/<target>`, with
symlinks for the historical names, by default (`OVVC_MUSL_OUT_DIR` overrides
it).

The GUI is not part of the static build. A static musl binary has no dynamic
loader, and the GUI window stack loads X11, Wayland, xkbcommon and Vulkan with
`dlopen`. Use the dynamic musl GUI build below.

### Dynamic musl GUI (Alpine)

```sh
apk add bash build-base pkgconf \
  x11-libs/libX11-dev x11-libs/libXcursor-dev x11-libs/libXi-dev \
  x11-libs/libXrandr-dev x11-libs/libxkbcommon-dev \
  wayland-dev mesa-dev vulkan-loader-dev
scripts/build-musl-gui.sh
```

The result is a dynamically linked musl binary in `dist/musl-gui/<target>`. It
runs on a musl userland with the desktop libraries and a Vulkan driver. It does
not run on a glibc desktop; build the normal GUI for glibc instead.

## Install from a release directory

The examples install into the current user's home. Replace `~/.local` with
`/usr/local` for a system-wide install and run the systemd commands as the
target user.

```sh
install -Dm755 ovvc ~/.local/bin/
for name in ovvc-gui ovvc-daemon ovvc-tui ovvc-irc ovvc-cli; do
    ln -sf ovvc ~/.local/bin/$name
done
install -Dm644 packaging/ovvc.desktop ~/.local/share/applications/ovvc.desktop
install -Dm644 packaging/icons/ovvc.svg \
    ~/.local/share/icons/hicolor/scalable/apps/ovvc.svg
for n in 16 24 32 48 64 128 256 512; do
    install -Dm644 "packaging/icons/ovvc-$n.png" \
        "$HOME/.local/share/icons/hicolor/${n}x${n}/apps/ovvc.png"
done
gtk-update-icon-cache -f -t ~/.local/share/icons/hicolor 2>/dev/null || true
install -Dm644 packaging/ovvc-daemon.service \
  ~/.config/systemd/user/ovvc-daemon.service
```

The CLI, TUI and GUI attach to the daemon over a per-user socket. The daemon
creates its directories on first run:

| Path | Contents |
| --- | --- |
| `~/.config/ovvc/` | `config.toml`, profiles and themes |
| `~/.local/share/ovvc/` | identity, redb store, attachments and `daemon.log` |
| `$XDG_RUNTIME_DIR/ovvc/` | daemon socket |

`OVVC_CONFIG_DIR`, `OVVC_DATA_DIR`, `OVVC_SOCKET` and `OVVC_SYSTEM_CONFIG`
override the defaults.

## systemd user unit

```sh
systemctl --user daemon-reload
systemctl --user enable --now ovvc-daemon.service
systemctl --user status ovvc-daemon.service
journalctl --user -u ovvc-daemon.service -f
```

The unit starts `ovvc-daemon --online` (the symlink; `ovvc daemon --online`
is equivalent) and restarts it on failure. Edit
`ExecStart` if the binary is not in `~/.local/bin`. The unit is a user unit and
runs inside the user manager; it needs a login session or lingering
(`loginctl enable-linger "$USER"`) to stay up after logout.

The GUI and TUI start their own daemon when none is running. With the user
service enabled they attach to it instead, so run either the service or let the
GUI start the daemon, not both with different data directories.

## Desktop entry

```sh
install -Dm644 packaging/ovvc.desktop ~/.local/share/applications/ovvc.desktop
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

The entry uses the freedesktop generic icon name `internet-chat`, so it renders
without shipping an icon file. `Exec=ovvc-gui` expects the binary on `PATH`; use
an absolute path if it is installed elsewhere. The desktop client starts the
daemon itself, so no service is required for a single-user desktop install.

## Signed release

The release directory contains the binaries, `LICENSE`, `README.md` and any
release notes. Build it, then sign it:

```sh
mkdir -p dist/release/0.5.0-alpha.1
cp dist/musl/x86_64-unknown-linux-musl/* dist/release/0.5.0-alpha.1/
cp target/release/ovvc-gui dist/release/0.5.0-alpha.1/
cp README.md LICENSE dist/release/0.5.0-alpha.1/

scripts/sign-release.sh dist/release/0.5.0-alpha.1
```

The script writes `SHA256SUMS` in the release directory and a detached
signature over it. It supports GPG and minisign and uses whichever key is
available:

```sh
# GPG, default secret key
OVVC_SIGN_BACKEND=gpg scripts/sign-release.sh dist/release/0.5.0-alpha.1

# GPG, a named key
OVVC_SIGN_BACKEND=gpg OVVC_GPG_KEY=<KEYID> scripts/sign-release.sh dist/release/0.5.0-alpha.1

# minisign
MINISIGN_SECRET_KEY=/path/to/ovvc-release.key \
  OVVC_SIGN_BACKEND=minisign scripts/sign-release.sh dist/release/0.5.0-alpha.1
```

If no key exists, the script still writes `SHA256SUMS`, prints the exact
key-generation and signing commands, and exits `2`. It never creates a key and
never invents a signature. No private key belongs in this repository.

`SHA256SUMS` uses the `sha256sum` layout, one artifact per line:

```
<64 lowercase hex digits><two spaces><file name>
```

It covers every regular file in the release directory except `SHA256SUMS` and
its signatures. The detached signature is `SHA256SUMS.asc` (GPG, armored) or
`SHA256SUMS.minisig` (minisign) and covers `SHA256SUMS` only.

### Verify a downloaded release

```sh
# GPG
gpg --verify SHA256SUMS.asc SHA256SUMS

# or minisign, with the published public key
minisign -Vm SHA256SUMS -p ovvc-release.pub

sha256sum -c SHA256SUMS
```

Publish the public key out of band with the release announcement. The secret
key stays offline.

## Not covered

* Distribution packages (`.deb`, `.rpm`, Flatpak, AppImage, Nix).
* Windows MSI and Windows runtime packaging.
* Automatic updates.
* A `1.0.0` version bump or tag; the workspace stays at `0.5.0-alpha.1` until
  the release gate is met.
