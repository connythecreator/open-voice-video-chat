# Physical two-machine voice harness

This directory is the repeatable **physical hardware across a network** proof
for OVVC voice. It runs one daemon on the founder PC, one on the laptop, and
checks a sealed WebRTC call over the LAN. Loopback is not accepted as
multi-machine evidence; the only fallback in this directory is a different
pair of physical machines.

## What it proves

Phase 1 starts a fresh commune and call with no restart:

- both daemons see a 2-member call;
- both report `transport=webrtc`, `e2ee=true`, `key_confirmed=true`,
  `played>0`, `rms>100`, and the same media epoch;
- neither daemon logged a rejected/stale voice control frame.

Phase 2 restarts the PC daemon, rejoins the call, and captures the current
repair behavior:

- both sides converge again to one epoch with sealed playback and
  `e2ee_errors=0`;
- the repair window contains none of the hard failures:
  - `the peer's key confirmation did not match`
  - `the hybrid key ciphertext did not decapsulate`
  - `has no usable media key`
  - `media encryption failed`
  - `rejected control frame`
  - a user-visible `outside the call` error.

The scan is not "any line containing confirmation". These deliberate recovery
lines are allowed and are recorded in the evidence under
`recovery, not failure:`:

- `rotated the call key after a confirmation that did not match`
- `rotated the call key after a ciphertext that did not decapsulate`

A line the daemon writes as `ignored stale voice control frame` is also
convergence noise (`log_only`, not a user-facing diagnostic). It stays in the
repair-window evidence but does not fail the run. The gate fails only on the
hard lines listed above.

A Phase 2 failure is informative: it is the media-key restart bug the daemon
team is fixing. The harness never edits the daemon to make a run pass.

## Prerequisites

- PC: x86_64, Rust toolchain, this repository.
- Laptop: x86_64, reachable over SSH with key auth, no Rust toolchain.
- The staged directory on the laptop (`~/ovvc-lan` by default).
- The PC's firewall must allow the chosen TCP port. `run.sh` prints
  `ovvc firewall check --port <port>` before starting. If it reports blocked
  or unknown, report the exact `ufw`/`nft` command from that output; do not
  claim the run succeeded.
- A free high port (default `45231`). `PORT=<n>` overrides it. The harness
  refuses to run if the port is already listening, so it cannot collide with
  the user's real daemon (which commonly holds `41000`).

The harness always uses fresh data directories under
`/tmp/opencode/physical/` and `/tmp/ovvc-physical-<run-id>/`. It never touches
`~/.local/share/ovvc` or the user's profile.

## Stage

```bash
scripts/physical/stage.sh
```

This builds `cargo build --release -p ovvc-daemon -p ovvc-cli`, builds the
small IPC probe from `probe/`, stops old harness daemons on the laptop, and
installs:

```
~/ovvc-lan/ovvc-daemon          # the daemon
~/ovvc-lan/ovvc-cli             # the command line
~/ovvc-lan/ovvc-physical-probe  # reads key_confirmed and full stats over IPC
```

It does not build the unified `ovvc`/GUI binary: the window crate is under
active work, and the daemon and CLI do not depend on it.

`--no-build` copies the existing local binaries instead.

Environment overrides: `LAPTOP_HOST`, `SSH_KEY`, `REMOTE_DIR`.

## Run

```bash
scripts/physical/run.sh             # Phase 1 and Phase 2
PHASE=1 scripts/physical/run.sh     # Phase 1 only
PHASE=2 scripts/physical/run.sh     # fresh call, then restart
```

Environment overrides: `PC_IP` (default `192.168.1.5`), `PORT` (default
`45231`), `LAPTOP_HOST`, `SSH_KEY`, `REMOTE_DIR`, `GUILD`, `CHANNEL`,
`WAIT_SECS`, `OUT_DIR`.

Exit codes: `0` requested phases passed, `2` Phase 1 failed, `3` Phase 2
failed, `4` environment/staging failure.

## Evidence

Every run writes under `/tmp/opencode/physical/<run-id>/`:

- `evidence.txt` — narrative, firewall verdict, per-side stats, verdicts;
- `phase1-*-stats.txt`, `phase2-*-stats.txt` — last probe sample per side;
- `pc-daemon.log`, `laptop-daemon.log` — the daemons' diagnostic logs;
- `pc-daemon-*.stderr.log`, `laptop-daemon-*.stderr.log` — lifecycle output;
- `phase2-*-repair-window.log` — exactly what was scanned after the restart;
- `*-join.err`, `*-probe.err` — command failures, when any.

The probe prints `key_confirmed`, which the CLI's `voice status` line does not
show. It attaches to an already-running daemon over the same Unix socket and
IPC protocol the CLI uses, and never starts a daemon.

## Why the probe exists

`ovvc voice status` prints the audio counters, transport, epoch and
`e2ee_errors`, but not `key_confirmed`. The harness must assert that field, so
`probe/` is a tiny standalone crate (kept out of the workspace) that reads
`VoiceSnapshot` and `VoiceAudio` over IPC and prints them as `key=value` lines.

## Pis

The Pi 4 (`192.168.1.101`) and Pi 3 (`192.168.1.189`) are aarch64. This
directory stages x86_64 only. A Pi run needs a working aarch64 target and
toolchain first; if the laptop is unreachable and that toolchain does not
already exist, report the blocker instead of substituting loopback.
