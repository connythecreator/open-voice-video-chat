# Media hub verification: star audio

Status: verification harness written on 2026-11-16 against main `1d5703c`.
The implementation workstreams are running in parallel, so the tests below
state the intended public behaviour and fail where the media plane is still
all-pairs. No production media, daemon, control or GUI code was changed here.
The files added are the two test files and the runner in `scripts/`, plus this
note.

## Status after the media-hub implementation

The star audio media plane is wired end to end in `main`. All five
`star_media_e2e` tests pass with three real daemon processes, the libp2p
transport and the 440 Hz null-backend tone. The four tests that were marked
`#[ignore]` are enabled again:

- `three_daemons_route_star_media_leaf_to_hub_only`
- `the_hub_mix_excludes_the_listener_and_the_hub_microphone`
- `killing_the_hub_rekeys_the_backup_and_resumes_audio`
- `a_leaf_rejoin_rekeys_and_resumes_star_audio`

What changed to close the gaps:

- `reconcile_rtc` and `forward_media` use the flat-star neighbour set, so a
  leaf opens a media peer only to the hub and the hub opens one to every leaf.
  A direct leaf-to-leaf frame is dropped before decrypt.
- The hub runs `ovvc_audio::HubMixer`, with one jitter buffer and decoder per
  leaf, one encoder per listener, per-listener mixing that excludes the
  listener and the hub microphone, Opus PLC, local playback and stats. The hub
  does not feed leaf packets into the mesh engine a second time.
- The key install is narrowed with `KeyTopology::for_call_with_hub` and
  `KeyTopology::peers_for`. A leaf installs only the hub, the hub installs
  every leaf, and each listener's downlink is sealed for that listener.
- A hub takeover rotates the keyring past the announced epoch and publishes a
  new `VoiceKey`. A leaf rejoin rotates and republishes as well. An aligned
  member may take a bounded number of remote advances per roster rotation, so
  members that rotated independently meet on the highest epoch instead of
  stopping at an intermediate one.
- The daemon samples CPU, memory, transport throughput, RTT, loss, active
  calls and recent failures, smooths the noisy fields and feeds them into
  `Priority` and the heartbeat. CPU, memory, RTT, loss and failures are
  eligibility and health thresholds, while bandwidth ranks in coarse buckets,
  so ordinary sampling phase does not churn a healthy hub.
- The elected hub reports the mixer's leaf source count as
  `VoiceAudioStats.peers`, and a leaf reports its current topology peer count.
  The engine's historical decoder count is no longer mistaken for the live
  star.

`the_elected_hub_advertises_sampled_capacity` passes against real samples.

## What was added

- `crates/ovvc-daemon/tests/star_media_e2e.rs`, three real daemon processes,
  a synthetic 440 Hz tone on the null backend, the libp2p transport and a
  star-scoped commune. Five tests cover media recipients, the per-listener
  mix, hub takeover, leaf rejoin and capacity sampling.
- `crates/ovvc-crypto/tests/star_keyring.rs`, the leaf-to-hub key rule, the
  per-listener re-seal, the takeover epoch and the two-member direct pair.
- `scripts/star-media-verify.sh`, a focused runner for the new tests and the
  existing direct-call regressions.

## Running it

Use a target directory that belongs to this checkout. The shared
`/home/conleth/Documents/code/ovvc/target` is also being written by the
parallel workstreams, and on 2026-11-16 a build there linked the media-policy
worktree's `CallTopology::Star` against this worktree's crypto code, so the
crypto crate failed with a variant that does not exist in this tree. The
runner defaults to the documented shared target but accepts
`OVVC_VERIFY_TARGET` and the commands below use an isolated subdirectory of it.

```sh
export CARGO_TARGET_DIR=/home/conleth/Documents/code/ovvc/target/media-verify

cargo test -p ovvc-crypto --test star_keyring
cargo test -p ovvc-daemon --test star_media_e2e -- --test-threads=1

# Direct-call regression, two real daemons.
cargo test -p ovvc-daemon --test audio_e2e -- --test-threads=1
cargo test -p ovvc-daemon --test rtc_audio_e2e -- --test-threads=1

# Control-plane takeover, three real daemons.
cargo test -p ovvc-daemon --test star_hub_e2e -- --test-threads=1

# Packet loss and reordering at the jitter layer.
cargo test -p ovvc-media jitter
```

The runner selects the same set:

```sh
scripts/star-media-verify.sh            # new star tests and the crypto rule
scripts/star-media-verify.sh --direct   # the two-person regressions
scripts/star-media-verify.sh --all      # everything above
```

## Acceptance checklist

| Plan acceptance item | Automated proof | Real-path proof | State on `1d5703c` |
| --- | --- | --- | --- |
| Three-daemon star shows leaf-to-hub media only, no leaf-to-leaf | `star_media_e2e::three_daemons_route_star_media_leaf_to_hub_only` asserts the signalled star, every leaf's only neighbour is the hub, the hub decodes two streams and each leaf decodes one | Physical PC, laptop and Pi run, `voice status` plus the per-listener mute check | Fails, each leaf decodes two streams (`peers: 2`), because the media plane is still all-pairs |
| Hub receives and decodes both leaves, each leaf hears the other leaf and the hub and not itself, the hub does not hear itself | `star_media_e2e::the_hub_mix_excludes_the_listener_and_the_hub_microphone` mutes all but one speaker and asserts the speaker's playback stays silent while every listener has real energy | Same physical run, one person speaks at a time and the speaker reports no self-echo | Passes today on the mesh. It is a necessary condition, not proof of mixing. Re-run after the star lands, it must still pass through the hub |
| The star keyring is leaf-to-hub only and each listener's media is sealed for that listener | `star_keyring::{a_leaf_installs_only_the_hub_and_the_hub_installs_every_leaf, the_hub_reseals_per_listener_and_leaves_cannot_read_each_other}` | Code review of the daemon key install, and the per-listener e2e above | Crypto rule passes. The daemon still installs every published peer key, so the runtime key set is not proven by a test |
| Killing the hub promotes the backup, publishes a new epoch, reconnects the leaves and resumes media | `star_media_e2e::killing_the_hub_rekeys_the_backup_and_resumes_audio`, `star_hub_e2e` for the election half | Physical run kills the hub daemon and reads `voice status` | Fails, the backup does take over but `key_epoch` stays at 4. No new `VoiceKey` is published |
| The elected hub's capacity is real and a health breach can replace it | `star_media_e2e::the_elected_hub_advertises_sampled_capacity`, health replacement unit tests in `ovvc-control` | Physical run with CPU load on the hub, watch the master change after `health_sustain_ms` | Fails, the hub advertises `Priority::local_for_call(3)` exactly. The health path itself is unit tested but cannot trigger from a constant sample |
| The mesh and two-person direct calls still pass | `audio_e2e`, `rtc_audio_e2e`, `star_keyring::a_two_member_call_uses_one_direct_pairwise_key_and_no_hub` | Physical two-person call on the same build | Passes, 3 of 3 libp2p tests and 1 of 1 WebRTC test |
| Three-daemon star test passes with a synthetic tone and null audio | The whole `star_media_e2e` file | Physical PC, laptop and Pi run with the same config | One of five passes. The other four are the gaps below |
| Physical PC, laptop and Pi run passes with the same star topology | Procedure below | Manual | Not run, owned by the operator |

## The star media tests

`three_daemons_route_star_media_leaf_to_hub_only` waits for the elected star,
then reads `VoiceAudioStats.peers` from each daemon. On the libp2p path this
counter is the number of remote authors the engine decoded, so it is the
observable media recipient count. The intended star is hub two, leaves one.
It also asserts every member plays audio with real RMS, so the hub hears both
leaves and each leaf hears the hub.

`the_hub_mix_excludes_the_listener_and_the_hub_microphone` narrows the call to
one unmuted speaker at a time and checks three cases, each leaf alone and the
hub alone. The speaker must have `peak == 0` and `rms <= 1.0` after the
existing jitter drains, while every listener must exceed `rms > 100`. It
holds the state for another stats window so an alternating correct and leaked
mix cannot pass on one sample. On the mesh this passes because no engine ever
receives its own packet, which is why it is a regression test rather than the
star proof.

`killing_the_hub_rekeys_the_backup_and_resumes_audio` waits for a stable
epoch before the kill, then requires the survivors to agree on the old backup
as master and hub, the third member as backup, a higher `key_epoch`, and the
dead hub still present in the roster. The last condition is deliberate, the
dead member lingers for the 20 s timeout, so an epoch change inside the 15 s
budget cannot be a later roster rotation.

`a_leaf_rejoin_rekeys_and_resumes_star_audio` leaves with the non-hub,
non-backup leaf, checks the remaining pair becomes `Mesh` with no hub and a
newer epoch, then rejoins and requires the star to reform on a newer epoch,
with hub two and leaves one again.

`the_elected_hub_advertises_sampled_capacity` compares the hub's advertised
`Priority` with `Priority::local_for_call(3)`. Equality means the daemon is
still sending the placeholder, not a sampled CPU, memory, bandwidth, RTT,
loss, active-call and failure report.

## Failure-case matrix

| Failure | Expected behaviour | Automated proof | Real run | State |
| --- | --- | --- | --- | --- |
| Hub death | The backup becomes master and hub, the third member becomes backup, the dead hub is never promoted or installed as backup | `star_media_e2e::killing_the_hub_rekeys_the_backup_and_resumes_audio`, `star_hub_e2e::killing_the_master_then_the_backup_never_elects_a_dead_peer` | Kill the hub daemon, read `voice status` on the survivors | Election passes. Media re-key fails, epoch stays at 4 |
| Backup takeover | A fresh epoch is published, the leaves reconnect to the new hub and audio resumes under the new pairwise keys | `star_media_e2e::killing_the_hub_rekeys_the_backup_and_resumes_audio`, `star_keyring::a_takeover_rekeys_every_leaf_and_rejects_the_old_epoch` | Same kill, then speak on both survivors | Fails, no new `VoiceKey` and no epoch advance |
| Leaf rejoin | The leaf leaves, the call becomes a direct pair, the rejoin reforms the star on a newer epoch and audio resumes | `star_media_e2e::a_leaf_rejoin_rekeys_and_resumes_star_audio`, `audio_e2e::a_member_rejoin_rotates_the_key_epoch_and_resumes_audio` | `/voice leave` then `/voice join` on one leaf | The epoch advances to 6 and the star reforms, but the leaf still decodes two streams |
| Stale key | A frame or key from the old epoch is rejected, never forwarded as plaintext, and the old hub key is gone after rotation | `star_keyring::a_takeover_rekeys_every_leaf_and_rejects_the_old_epoch`, `media_crypto::{malformed_and_wrong_key_frames_are_rejected, keyring_round_trip_rotate_and_clear}` | Hard to inject on the physical run without a test hook | Crypto layer passes. No process-level stale-frame injection exists |
| No audio device | An explicit `pipewire` backend on a build without the feature refuses to start, `auto` reports the fallback, a null build still carries the call | `feature_wiring::an_explicit_pipewire_backend_without_the_feature_refuses_to_start`, `feature_wiring::a_default_build_reports_null_and_a_pipewire_build_reports_auto`, `scripts/audit-feature-wiring.sh` | Start the Pi with null audio and confirm capture and playback counters | Existing tests pass, no star-specific change needed |
| Packet loss | A missing downlink packet becomes one concealed frame, playback continues, loss is counted | `ovvc-media jitter::tests::a_lost_packet_yields_one_concealed_frame` | Impair the link with `tc netem loss` on the Pi or laptop | Jitter layer passes, no star-level loss injection |
| Reordering | Reordered downlink packets play in sequence and the reorder is counted | `ovvc-media jitter::tests::reordered_packets_play_in_sequence`, `ovvc-crypto media_crypto::replay_and_out_of_order_counters` | Impair the link with `tc netem delay` and reorder | Jitter and crypto layers pass, no star-level reordering injection |

## Physical run: PC, laptop and Pi

Use the same build on all three machines. The Pi is the third leaf and the
spare backup, so a hub death on the PC or laptop still leaves two machines to
prove the takeover.

1. Build on each machine. On the PC and laptop, `source
   scripts/audio-dev-env.sh && cargo build --release -p ovvc-daemon -p ovvc-tui
   -p ovvc-cli --features pipewire`. On a Pi without a usable PipeWire session,
   build the default null backend and run it with `OVVC_AUDIO_TEST_TONE=440`,
   then read the counters rather than listening to the tone.
2. Write the same media policy into each config, `call_scope = "star"`,
   `[policy.media.hub] mode = "elected"` and `trust = "trusted"`, and set
   `[media] transport = "libp2p"` for the first pass. Repeat the run with the
   frontend default `webrtc` once the libp2p star passes.
3. Start the daemons or TUIs with fixed ports, PC `41000`, laptop `41001`, Pi
   `41002`, and explicit LAN addresses rather than `0.0.0.0` if the invite
   advertises only wildcard addresses.
4. On the PC, create the commune and `#standup`, then `/invite`. Join the
   laptop and the Pi with the invite, all three in the same voice channel.
5. Read `ovvc voice <commune> status standup` on each machine. Expect a star
   topology, one hub, one backup, the same key epoch on all three, `e2ee=true`
   and a backend of `pipewire`, or `null` on the Pi.
6. One person speaks at a time. Every other machine must hear the speaker, the
   speaker must not hear themselves, and the hub must not echo its own
   microphone. Repeat for the hub and both leaves.
7. Kill the hub process, `kill "$(jq -r .pid <data-dir>/daemon.json)"`. Expect
   the backup to be master and hub within about five seconds, the third member
   to be backup, the epoch to increase, and audio to resume on the survivors.
8. Rejoin a leaf with `/voice leave` and `/voice join`. Expect the star to
   reform, the epoch to increase again and audio to resume.
9. Impair the link on one leaf with `tc qdisc add dev <iface> root netem loss
   5% delay 40ms reorder 25% 50%`, then remove it with `tc qdisc del dev
   <iface> root`. Playback must continue with concealed frames and no plaintext
   fallback.
10. Capture the `voice status` output for each step, the daemon log, the
    epoch values and the topology line. Record the result in the table above.

For the Pi, a null backend proves the control, key and transport path but not
a real speaker. If no USB headset is available, say so in the report and do not
claim the Pi's live audio as verified.

## Two-person direct path regression

A two-member channel call is a direct pair under every call scope, including
an explicit `Star`, so it must never be forced through a hub. The automated
proof is:

```sh
cargo test -p ovvc-daemon --test audio_e2e -- --test-threads=1
cargo test -p ovvc-daemon --test rtc_audio_e2e -- --test-threads=1
cargo test -p ovvc-crypto --test star_keyring a_two_member_call_uses_one_direct_pairwise_key_and_no_hub
```

The physical regression is the existing two-person call on the PC and laptop,
where `voice status` must report `mesh`, no hub, one pairwise key and audio in
both directions. The elected master and backup may still be named, but the hub
role is unused at two members.

## Gaps closed by this implementation

1. `reconcile_rtc` and `forward_media` use the topology neighbour set, so a
   leaf sends only to the hub and the hub sends one downlink per leaf.
2. The daemon narrows the key install with `KeyTopology::peers_for`. The
   `star_keyring` tests prove the key rule and the e2ee diagnostics prove the
   installed peer set at runtime. There is still no IPC reply that lists the
   installed key peers by name.
3. `ovvc_audio::HubMixer` provides one jitter buffer and decoder per leaf, a
   per-listener mix that excludes the listener and the hub microphone, one
   encoder per listener, Opus PLC and encode stats. It is wired into the
   daemon and covered by unit tests.
4. Takeover and leaf rejoin rotate the epoch, publish a new `VoiceKey` and
   converge the members on it.
5. The elected hub advertises sampled CPU, memory, bandwidth, RTT, loss,
   active calls and failures. A sustained health breach can replace the hub,
   and a replacement must clear the breach by a margin so sampling phase does
   not churn the role.

## Remaining gaps

- Stale-key, packet-loss and reordering are proven at the crypto and jitter
  layers only. The daemon path has no hook to inject an old-epoch frame or a
  lossy or reordered downlink, so the matrix rows above remain partial until
  such a hook or a real network impairment run exists.
- The physical PC, laptop and Pi run is still owned by the operator. The
  automated proof is the three-daemon loopback suite on this machine.
- Video and the server hub are out of scope for this phase and are not
  claimed complete.

## Evidence log

Run on 2026-11-16 in this worktree with
`CARGO_TARGET_DIR=/home/conleth/Documents/code/ovvc/target/media-verify`.

| Command | Result |
| --- | --- |
| `cargo test -p ovvc-crypto --test star_keyring` | 4 passed, 0 failed |
| `cargo test -p ovvc-daemon --test star_media_e2e -- --test-threads=1` | 1 passed, 4 failed, 70.69 s |
| `... star_media_e2e three_daemons_route_star_media_leaf_to_hub_only` | Failed, leaf `peers: 2`, expected 1 |
| `... star_media_e2e the_hub_mix_excludes_the_listener_and_the_hub_microphone` | Passed on the mesh, 19.18 s |
| `... star_media_e2e killing_the_hub_rekeys_the_backup_and_resumes_audio` | Failed, backup took over with master and hub correct, epoch stayed 4 |
| `... star_media_e2e a_leaf_rejoin_rekeys_and_resumes_star_audio` | Failed, epoch advanced to 6 but leaf `peers: 2`, expected 1 |
| `... star_media_e2e the_elected_hub_advertises_sampled_capacity` | Failed, priority equals `Priority::local_for_call(3)` exactly |
| `cargo test -p ovvc-daemon --test audio_e2e -- --test-threads=1` | 3 passed |
| `cargo test -p ovvc-daemon --test rtc_audio_e2e -- --test-threads=1` | 1 passed |
| `cargo test -p ovvc-daemon --test star_hub_e2e -- --test-threads=1` | 3 passed |
| `cargo test -p ovvc-media jitter` | 13 passed |
| `cargo test -p ovvc-crypto --test media_crypto` | 16 passed |

## Evidence log: star audio implementation

Run on 2026-11-16 with
`CARGO_TARGET_DIR=/home/conleth/Documents/code/ovvc/target/media-hub`.

| Command | Result |
| --- | --- |
| `cargo test -p ovvc-daemon --test star_media_e2e -- --test-threads=1` | 5 passed, 0 failed, about 133 s |
| `cargo test -p ovvc-daemon --test star_hub_e2e -- --test-threads=1` | 3 passed, 0 failed, about 70 s, repeated twice |
| `cargo test -p ovvc-daemon --test audio_e2e -- --test-threads=1` | 3 passed, 0 failed |
| `cargo test -p ovvc-daemon --test rtc_audio_e2e -- --test-threads=1` | 1 passed, 0 failed |
| `cargo test -p ovvc-crypto --test star_keyring` | 4 passed, 0 failed |
| `cargo test -p ovvc-crypto --test media_crypto` | 16 passed, 0 failed |
| `cargo test -p ovvc-media jitter` | 13 passed, 0 failed |
| `cargo test -p ovvc-audio --lib` | 65 passed, 0 failed |
| `cargo test -p ovvc-control --lib` | 62 passed, 0 failed |
| `cargo test -p ovvc-daemon --bin ovvc-daemon` | 63 passed, 0 failed |
