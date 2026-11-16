# Star hub phase: election, policy and snapshot slice

Status: implemented in the detached worktree `/home/conleth/Documents/code/ovvc-backend`
at main commit `59f78dd`, not committed. Date: 2026-11-16.

## Scope implemented

This is the first coherent slice of the star media hub. It makes the hub
election real and visible, and it keeps the media path honest where forwarding
does not exist yet.

### 1. Call scope and hub policy

- Added `CallScope` with `Auto`, `Mesh` and `Star` in
  `crates/ovvc-core/src/policy.rs`. `Auto` keeps the mesh up to `MESH_LIMIT = 6`
  and then switches to a star, `Star` switches as soon as a call has three
  members, and `Mesh` never grows a hub, which is the paranoid mesh.
- Added `HubMode` with `Elected`, `Server` and `None`, `HubTrust` with
  `Trusted` and `CiphertextOnly`, and `HubPolicy` with `allow_mixing`,
  `allow_video_forwarding` and `min_trust_tier`.
- Added `media: MediaPolicy` to `GuildPolicy`, so the per-commune policy is one
  document rather than a guild policy and an unrelated media default.
- Added `call_scope` and `hub` to `MediaPolicy`. The old `topology` field is
  kept as a legacy mirror so an older configuration file still loads, and
  `MediaPolicy::validate` now rejects a mesh with a hub, a star or auto scope
  with no hub, a ciphertext-only hub that claims to mix, and a trust tier above
  one, because the local daemon advertises tier 1.
- The presets are explicit. `standard()` and `private()` use `Auto` with a
  trusted elected hub, and `paranoid()` uses `Mesh` with `HubPolicy::none()`.
- The daemon's `policy_view` fills the guild media policy from
  `config.policy.media` until signed policy events land, and the control hub
  uses the same value, so the read model and the call derive the same scope.
- A two-member channel call is always a direct media pair. `topology_for`
  returns `Mesh` for two members under every scope and `VoiceSnapshot.hub` is
  `None`, though the election may still name a coordinator today. A dedicated
  one-to-one call type, when it exists, should bypass the election entirely.

### 2. Capacity-aware hub election

- Extended `Priority` with download headroom, CPU load, core count, hardware
  encode and decode, active calls, hub cooldown, worst-case RTT, loss,
  unreachable member count and measured member count.
- Added eligibility floors to `ElectionConfig`, so a candidate below the
  upload, download, CPU, active-call, RTT, loss or battery floor is not
  ranked, and a candidate that reports an unreachable member is ineligible.
- The ranking is deterministic. It compares trust, reachability, unreachable
  members, worst RTT, RTT, CPU, hardware encode and decode, upload, download,
  cores, active calls, cooldown, loss, battery and uptime, then falls back to
  the lower author id. `member_count` is deliberately not a ranking field,
  because ranking on it rewarded whoever joined last and saw the fullest
  roster.
- Added health monitoring on the master's heartbeat. A bad RTT, loss or CPU
  sample starts a timer, a healthy sample clears it, and only a breach that
  lasts `health_sustain_ms` (three seconds by default) replaces the master.
- The master and backup remain the existing election state, but the signalled
  topology is now driven by the score. `Election::master` is the hub, and
  `ControlSession::sync_voice_hubs` moves every call onto it, so a static
  lowest-author root is only the fallback before an election settles.
- Every claim now carries a last-seen time, a `claim_timeout_ms` of 20 s for
  the voice member window, and a shorter `candidate_freshness_ms` of 3 s for
  promotion. `Election::tick` drops a claim past the member timeout, and a
  master that loses its lease is removed from the claims before a replacement
  is chosen, so a dead master cannot become the backup or be elected again
  later. A claim that is merely missing a heartbeat expires on its own timer
  even when there is no master.
- Promotion requires positive liveness after the expired master's lease plus
  grace. A candidate's last heartbeat must be strictly after that instant, so
  a claim that was merely fresh before the master died is not enough. The 3 s
  freshness is an additional bound. `best_candidate`, the `fresh_backup` fast
  path that `tick` uses before the ordinary candidate search, and the
  candidate view all apply both rules.
- A live candidate proves liveness on its next heartbeat, so a takeover waits
  for at most one heartbeat interval after the master's lease plus grace. The
  daemon sends member heartbeats once a second, and the reverse failover test
  observes the survivor become master inside a 10 s budget, well under the
  20 s member timeout. The normal case where the backup heartbeats after the
  expiry can promote on that heartbeat. The case where every candidate is
  silent leaves no master, which is honest rather than promoting a dead claim.
- `recompute` now uses the same lease plus grace expiry check as `tick`, so a
  heartbeat at the lease boundary cannot promote before the grace. The
  backup role can still be advertised for a fresh claim that has not
  heartbeated since the expiry, but it cannot be promoted without proving
  liveness against the next master's expiry, and `tick` clears a backup past
  the 3 s freshness.
- `replace_unhealthy_master` parks the old master out of both roles for the
  health window, so an unhealthy hub cannot be installed as the backup and
  cannot take the role straight back on its next heartbeat.
- A backup whose priority improves above the master now enters the ordinary
  pre-emption path instead of returning early, so a better standby can take
  over after the dampening window rather than waiting for a lease failure.

Three real election bugs surfaced in the three-daemon tests and are fixed
here. The first was a split brain, because a peer that elected itself first
renewed its own lease every heartbeat while other peers elected someone else. A
heartbeat from a better candidate may now pre-empt after the normal dampening
window, and a claim from a candidate that was not in the opening round may
pre-empt immediately. The second was a partial roster, because a plain member
only advertised its priority once at join. Every call member now refreshes its
priority on the heartbeat tick, not only the master and backup, so the backup
is the true runner-up. The third was stale liveness, because a dead master's
claim stayed in the map after takeover and could later be ranked as master or
backup. The claim timestamp, the takeover removal and the degraded cooldown
close that path. A fourth refinement is positive liveness: a backup whose last
heartbeat is before the master expiry is not promoted even when its claim is
still inside the 3 s freshness window, because freshness alone does not prove
the backup survived the master.

### 3. Snapshot, CLI and client state

- `VoiceSnapshot` now carries `hub`, `scope`, `hub_policy` and `key_epoch`
  beside the existing master, backup and term.
- `VoiceSnapshot::apply_hub` recomputes the signalled topology from the member
  list, the scope and the elected hub, and sets the hub and trust fields.
- `VoiceSnapshot::hub_can_decrypt` and `hub_can_mix` expose the hub trust
  boundary to a frontend.
- Added `VoiceChange::MediaChanged`, so a hub, topology or key epoch change is
  a visible voice update on every frontend, not only in a control snapshot.
- The control session records the newest announced `VoiceKey` epoch per call
  and stamps it into every snapshot.
- The CLI `voice status` now prints the signalled topology, the hub, master,
  backup, trust and key epoch, and a media line that says
  `mesh (hub forwarding pending)` with `keys all-pairs (leaf->hub pending)`, so
  it states the keyring that is actually installed. A star member is marked
  `[hub]`, a mesh or direct coordinator keeps `[master]`, and the standby is
  marked `[backup]`.
- The TUI labels a forwarding call `star`, keeps a persistent
  `media mesh (forwarding pending)` line with the all-pairs key truth, adds a
  `[hub]` or `[master]` marker per member plus `[backup]`, and prints the hub,
  backup, trust and epoch in the call panel and on a media change.
- The GUI labels a forwarding call `star`, shows
  `media mesh (forwarding pending)` and the all-pairs key truth, prints hub,
  master, backup, trust and epoch, and marks members `[hub]`, `[master]` or
  `[backup]` as appropriate. The render fixtures carry the new snapshot
  fields.
- The `min_trust_tier` floor is limited to 0 or 1 because the local daemon
  advertises tier 1. A floor of 2 or 3 would validate but leave every
  production peer ineligible, so it is now rejected rather than silently
  producing a star with no eligible hub.

### 4. Leaf-to-hub key model

- Added `KeyTopology` in `crates/ovvc-crypto/src/topology.rs` with `AllPairs`
  and `Star { hub }`.
- `KeyTopology::for_call` maps a mesh to all-pairs and a forwarding topology
  to a star.
- `KeyTopology::for_call_with_hub` maps a trusted star to the leaf-to-hub key
  set and a ciphertext-only star back to all-pairs, because a hub that cannot
  decrypt cannot re-seal and the leaves must seal per recipient.
- `peers_for` returns the exact key peers for a leaf, the hub and a relay, in
  deterministic member order, and the tests cover all three.

The daemon still installs every published peer key and still sends media to
every other member. That is the interim all-pairs media path, and narrowing it
without forwarding would silence a call. The forwarding design and the ordered
remaining work are in `HUB-FORWARDING.local.md`.

## Wire and protocol changes

- `CONTROL_VERSION` moves from 5 to 6 because `Priority` gained fields. The
  frame is postcard-decoded before `verify`, so an incompatible shape can fail
  at decode or at the version check, and an old frame is not promised to reach
  the version check. The version test asserts a version 5 frame is refused
  once it does reach the check, as well as versions 1 to 4.
- `IPC_VERSION` moves from 15 to 16 and `IPC_PROTOCOL` from `4.0` to `5.0`.
  `VoiceSnapshot` gained four fields, `GuildPolicy` gained `media`, and
  `MediaPolicy` gained `call_scope` and `hub`, all postcard-incompatible. An
  old daemon is refused at the handshake instead of misdecoding a voice or
  policy frame.
- The control `Priority` extension is the only control-frame shape change.
  No new `ControlKind` was needed, because the hub policy travels in the
  per-commune read model and the elected hub is derived from the same signed
  claims on every peer.
- The config file format is additive. A version 2 file with no
  `policy.media.call_scope` or `policy.media.hub` gets the shipped `Auto` and
  elected hub defaults, and an explicit `call_scope = "star"` with a
  `[policy.media.hub]` table loads and validates.

## Test evidence

All commands ran in `/home/conleth/Documents/code/ovvc-backend` with
`CARGO_TARGET_DIR=/home/conleth/Documents/code/ovvc-backend/target`.

- `cargo check --workspace --all-targets`
  - result: finished, no errors.
- `cargo clippy -p ovvc-core -p ovvc-media -p ovvc-control -p ovvc-config -p ovvc-crypto -p ovvc-ipc -p ovvc-daemon -p ovvc-cli -p ovvc-tui -p ovvc-gui --all-targets`
  - result: finished, no warnings.
- `cargo test -p ovvc-core -p ovvc-media -p ovvc-control -p ovvc-config -p ovvc-crypto -p ovvc-ipc`
  - result: every unit test and doctest passed, including 59 control tests,
    45 config tests, 6 crypto lib tests plus 16 crypto integration tests, 34
    IPC tests, 101 media tests, 55 core lib tests and the core storage and wire
    integration tests.
- `cargo test -p ovvc-daemon --bin ovvc-daemon`
  - result: 52 passed.
- `cargo test -p ovvc-daemon --test star_hub_e2e -- --test-threads=1` (three
  consecutive runs)
  - result: 3 passed each time, in 60.91 s, 59.84 s and 61.91 s.
  - The election test starts three real daemons with a star-scoped config,
    creates one commune and one voice channel, joins all three over real libp2p
    links, waits for all three snapshots to agree on the same hub and backup,
    asserts a flat star with the elected hub as root, asserts a published key
    epoch, and asserts the lowest author id won the deterministic tie with the
    runner-up as backup. The wait requires that final deterministic state, not
    just the first moment the three daemons agree, so a transient early
    agreement cannot pass the test.
  - The first failover test kills the master, asserts the old backup takes
    over and the dead master is not the backup and is gone from the live
    candidate list, then kills the new master, asserts the last member becomes
    master and does not elect the dead master, and finally waits through the
    20 s voice member timeout for both dead members to leave the roster.
  - The second failover test kills the backup first and then the master inside
    the claim window. It samples the survivor's snapshot every 50 ms for up to
    10 s, sets a flag if the dead backup ever appears as master, and fails if
    it does. It asserts the survivor becomes master, which exercises the
    positive-liveness hold and the 3 s freshness against the 20 s member
    timeout. The 10 s budget is deliberately shorter than that timeout. The
    reverse test alone took 14.02 s including the three-daemon setup and the
    initial convergence.
- `cargo test -p ovvc-daemon --test voice_e2e --test voice_late_join_e2e --test audio_e2e --test rtc_audio_e2e -- --test-threads=1`
  - result: voice_e2e 1 passed, voice_late_join_e2e 3 passed, audio_e2e 3
    passed, rtc_audio_e2e 1 passed.
  - This is the existing two-person signalling and audio path, including the
    WebRTC tone and the E2EE epoch rotation on rejoin, all unchanged.
- `cargo test -p ovvc-daemon --test e2e profile_ops_and_the_direct_message_list_roundtrip -- --test-threads=1`
  - result: 1 passed.
- `cargo test -p ovvc-client --test facade direct_messages_converge_over_two_nodes -- --test-threads=1`
  - result: 1 passed.
- `cargo test -p ovvc-tui --bin ovvc-tui`
  - result: 85 passed, 1 ignored.
- `cargo test -p ovvc-cli --bin ovvc`
  - result: 8 passed.
- `cargo test -p ovvc-gui --lib`
  - result: 80 passed.
- `cargo test -p ovvc-gui --test render`
  - result: 31 passed.

## Remaining work

The media path is still all-pairs. The next slice is the actual forwarding,
mixing, hub-only WebRTC connections, takeover re-keying and server hub
injection. The detailed contract, the key-set distinction between a trusted
hub and a ciphertext-only relay, and the ordered work are in
`HUB-FORWARDING.local.md`.

The election also still advertises a placeholder machine in
`Priority::local()`. CPU, upload, download, worst-case RTT, loss and per-member
reachability need real sampling before a production star, and the selection
should move from the configuration stand-in to signed policy events.

## Verifier follow-up

The independent verifier raised two blockers and a list of lower-risk items.
All of them are addressed in this worktree:

- Stale claims now have liveness, a 20 s member timeout and positive-liveness
  promotion. A candidate must have heartbeated after the expired master's
  lease plus grace before it can be promoted, and the 3 s freshness is an
  additional bound. `best_candidate`, the `fresh_backup` fast path and the
  candidate view all apply both rules. `recompute` uses the same lease plus
  grace expiry check as `tick`, so a heartbeat at the lease boundary cannot
  promote early. The verifier's exact A 1000, B 1600, C 4000, tick 4501 case
  is a unit test that reaches `fresh_backup` and asserts the dead backup is
  not promoted.
- The reverse failover e2e samples the survivor's snapshot every 50 ms for up
  to 10 s, keeps a flag if the dead backup ever appears as master, and fails
  if it does. The 10 s budget is shorter than the 20 s member timeout, so the
  test proves the positive-liveness hold rather than the claim expiry. The
  original master-then-backup sequence remains and waits through the 20 s
  member timeout.
- The TUI, GUI and CLI now agree on the signalled topology, the actual
  `media mesh (forwarding pending)` path, the all-pairs keyring, the hub,
  backup, trust and epoch, and the `[hub]`, `[master]` and `[backup]` markers.
  The GUI no longer hard-codes `mesh`, the CLI no longer claims
  `keys leaf->hub`, and a mesh or direct call keeps its `[master]` marker.
- The trust floor is limited to 0 or 1, a backup that overtakes the master can
  pre-empt after dampening, the version test refuses a version 5 frame at
  version 6, the control wire note now says postcard decoding can fail before
  the version check, the reachability doc matches the value, `topology_for`
  uses the minimum author id, and the previously dead `key_epoch` fields are
  now updated when a `VoiceKey` advances the epoch.
- The one-to-one wording is corrected in the code and both notes. The current
  code has no dedicated one-to-one call type, a two-member channel call is a
  direct media pair, and the election may still name a coordinator while
  `VoiceSnapshot.hub` stays `None`.

## Integration conflicts with main

There is no conflict with the main checkout. The work is a detached worktree
at `59f78dd`, the main tree and the design tree were not edited, and nothing
was committed. The only files changed are the ones listed by
`git status --short` in the worktree. The protocol and IPC bumps mean a daemon
built from this worktree will refuse an older client at the handshake, which
is the intended fence rather than a silent misdecode.

## Patch

The diff is the worktree working tree, not a commit. The complete patch is at
`/home/conleth/Documents/code/ovvc-backend/star-hub-phase.patch`, and it
includes the tracked changes, the two new source files and the two notes.
It was produced with:

```text
git add -N HUB-PHASE.md crates/ovvc-crypto/src/topology.rs \
  crates/ovvc-daemon/tests/star_hub_e2e.rs
git diff --binary > star-hub-phase.patch
git reset
git diff --no-index -- /dev/null HUB-FORWARDING.local.md >> star-hub-phase.patch
```

The ignored `HUB-FORWARDING.local.md` is included with an explicit append
because `*.local.md` is in the worktree `.gitignore`, which is also why it does
not appear in `git status --short`. The patch applies with `git apply` from
the worktree root.
