# Manual testing

This is the by-hand pass for the custom sealed UDP media path. It covers what a
release should feel like, not every internal counter.

## Build

```text
cargo build --release -p ovvc-gui -p ovvc-cli -p ovvc-tui
```

Camera and screen video work in the default build, which compiles the V4L2
camera (`v4l2`) through the daemon's `native-media` feature. A build made with
`--no-default-features --features all` leaves the camera out, so it needs
`--features v4l2` for a video test. The GUI spawns the daemon binary from the
same target directory:

```text
cargo build --release -p ovvc-daemon --features v4l2
```

## One machine, two windows

```text
scripts/manual-udp-call.sh
```

This creates two isolated data directories and starts a GUI for each, both
configured with `[media] transport = "udp"`. Then:

1. Window A: start a commune.
2. Window A: open the invite action and copy the code.
3. Window B: join with the code.
4. Both windows: join the same voice channel.
5. Speak. Each side should hear the other. The VOICE panel link line should
   read `link: udp  sealed per packet  rtt=-  lost=-  relay=-`.
6. Expert mode: the connection block should show `transport` and, when STUN is
   configured, `nat <mapping> · <allocation> (N samples)`.

Headphones are recommended, because both clients capture and play on the same
machine.

## Two machines

Run the same pattern with one GUI per machine, using a release build on each.
The data directories are per user, so the default paths are fine. For a
LAN-only test, leave `daemon.network.stun_servers` empty: the candidate is the
host address. Across a NAT, configure two STUN endpoints on both machines:

```toml
[daemon.network]
stun_servers = ["stun.l.google.com:19302", "stun1.l.google.com:19302"]

[media]
transport = "udp"
```

The media socket publishes its observed public mapping, both sides punch, and a
failed punch scans the peer's predicted ports. A symmetric NAT with an
unpredictable allocation may still fall back; switch `transport` to `"webrtc"`
or `"libp2p"` to compare.

## What to look for

- Audio is intelligible in both directions, with no one-sided call.
- Muting and deafening take effect on both sides.
- The link line names `udp` and the expert block shows a plausible NAT profile.
- Video (with `v4l2`): a camera on A appears on B within a couple of seconds,
  including after B joins late; the first frame should be a keyframe.
- Leaving the call stops audio on both sides; the daemon log has no repeated
  media errors.
- Restarting the daemon and reopening the window reconnects and resumes.
