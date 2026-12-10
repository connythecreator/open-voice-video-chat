# Per-sender adaptive voice profiles Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship the Opus Standard and Low voice tiers as a per-sender adaptive choice, driven by signed receiver loss reports, with the star hub choosing a profile per listener.

**Architecture:** `ovvc-media` owns a clock-free sequence-quality window and a deterministic profile controller. `ovvc-audio` applies the chosen profile to the microphone encoder and to each hub listener encoder, and exposes the received quality samples in its stats. `ovvc-control` carries the reports and the current source profile. The daemon feeds reports into the engine or mixer and signs the outgoing quality frame.

**Tech Stack:** Rust 2024 workspace, `opus-pure` for Opus, `postcard` control and IPC frames, the existing null audio backend for tests.

**Spec:** `docs/superpowers/specs/2026-12-03-per-sender-voice-profiles-design.md`

## Global Constraints

* Opus only. Codec 2, `voice-minimal`, push-to-talk-only calls and 40 ms frames are out of scope.
* `Standard` is 48 kHz fullband at 10 kbps, `Low` is narrowband at 6 kbps, both 20 ms frames.
* Every decoder and every capture and playback graph stays at 48 kHz. Do not add a resampler dependency.
* `CONTROL_VERSION` moves from 9 to 10.
* `IPC_PROTOCOL` moves from 9.5 to 10.0 and `IPC_VERSION` from 25 to 26.
* `audio.profile = "voice-minimal"` is a validation error with a message naming the missing Codec 2 backend.
* `MIN_BITRATE_KBPS` in `ovvc-rtc` becomes 6.
* No new dependencies.
* British spelling. No em dashes or semicolons in new prose.
* Every task keeps `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and the Windows MSVC cross-check green.

## Review Focus

These are the failure modes a person will hit that the spec implies. Each one has a test in the owning task.

1. A sequence wrap or heavy reordering is reported as loss. Task 1 pins the wrap and reorder cases.
2. A deafened or muted receiver forces a sender down. Task 1 pins `expected == 0`, Task 4 pins the controller keeping the current profile on an empty report.
3. A report names an author outside the call, or repeats an author. Task 6 pins frame validation and Task 8 pins the roster filter.
4. A roster change removes `Low` from the common set while a sender is already on it. Task 2 pins `set_allowed` clamping, Task 4 pins the engine applying it.
5. A hub change leaves a stale listener controller or a stale profile. Task 5 pins listener removal, Task 9 pins mixer reconciliation.

---

### Task 1: Receive quality window

**Files:**
- Create: `crates/ovvc-media/src/quality.rs`
- Modify: `crates/ovvc-media/src/lib.rs` (module and exports)
- Test: `crates/ovvc-media/src/quality.rs` (unit tests)

**Interfaces:**
- Consumes: `ovvc_media::jitter::extend_sequence`, `AuthorId`.
- Produces:
  - `pub const QUALITY_WINDOW_SEQUENCES: u32 = 100;`
  - `pub const MAX_QUALITY_SEQUENCES: usize = 512;`
  - `pub struct PeerQuality { pub sender: AuthorId, pub loss_permille: u16, pub received: u32, pub expected: u32 }`, deriving `Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize`.
  - `pub struct PeerQualityReport { pub reporter: AuthorId, pub quality: PeerQuality }`, deriving the same plus `Copy`.
  - `pub struct ReceiveQuality` with `new()`, `observe(seq: u16)`, `sample(sender: AuthorId) -> Option<PeerQuality>`, `reset()`.
  - `pub struct ReceiveQualitySet` with `Default, Clone, PartialEq, Eq`, `observe(sender: AuthorId, seq: u16)`, `reports() -> Vec<PeerQuality>`, `remove(sender: AuthorId)`, `reset()`.

- [ ] **Step 1: Write the failing tests**

In `quality.rs`, add tests with these names and assertions:

```rust
#[test]
fn in_order_packets_report_no_loss() {
    let mut q = ReceiveQuality::new();
    for seq in 0..10 { q.observe(seq); }
    let sample = q.sample(AuthorId([1; 32])).expect("sample");
    assert_eq!(sample.received, 10);
    assert_eq!(sample.expected, 10);
    assert_eq!(sample.loss_permille, 0);
}

#[test]
fn a_gap_is_loss() {
    let mut q = ReceiveQuality::new();
    for seq in [0, 1, 3, 4] { q.observe(seq); }
    let sample = q.sample(AuthorId([1; 32])).expect("sample");
    assert_eq!(sample.expected, 5);
    assert_eq!(sample.received, 4);
    assert_eq!(sample.loss_permille, 200);
}

#[test]
fn reordering_is_not_loss() {
    let mut q = ReceiveQuality::new();
    for seq in [0, 2, 1, 3] { q.observe(seq); }
    assert_eq!(q.sample(AuthorId([1; 32])).unwrap().loss_permille, 0);
}

#[test]
fn a_sequence_wrap_is_not_loss() {
    let mut q = ReceiveQuality::new();
    for seq in [65_534, 65_535, 0, 1] { q.observe(seq); }
    assert_eq!(q.sample(AuthorId([1; 32])).unwrap().loss_permille, 0);
}

#[test]
fn a_late_packet_below_the_window_is_ignored() {
    let mut q = ReceiveQuality::new();
    for seq in 0..200 { q.observe(seq); }
    q.observe(0);
    let sample = q.sample(AuthorId([1; 32])).unwrap();
    assert_eq!(sample.expected, QUALITY_WINDOW_SEQUENCES);
    assert_eq!(sample.received, QUALITY_WINDOW_SEQUENCES);
    assert_eq!(sample.loss_permille, 0);
}

#[test]
fn a_silence_longer_than_the_window_starts_fresh() {
    let mut q = ReceiveQuality::new();
    q.observe(0);
    q.observe(500);
    let sample = q.sample(AuthorId([1; 32])).unwrap();
    assert_eq!(sample.expected, 1);
    assert_eq!(sample.loss_permille, 0);
}

#[test]
fn an_empty_window_has_no_sample() {
    let q = ReceiveQuality::new();
    assert!(q.sample(AuthorId([1; 32])).is_none());
}

#[test]
fn the_set_reports_only_senders_it_has_seen() {
    let mut set = ReceiveQualitySet::default();
    set.observe(AuthorId([1; 32]), 0);
    set.observe(AuthorId([1; 32]), 1);
    set.observe(AuthorId([2; 32]), 7);
    let reports = set.reports();
    assert_eq!(reports.len(), 2);
    assert!(reports.iter().any(|r| r.sender == AuthorId([1; 32]) && r.expected == 2));
    assert!(reports.iter().any(|r| r.sender == AuthorId([2; 32]) && r.expected == 1));
    set.remove(AuthorId([1; 32]));
    assert_eq!(set.reports().len(), 1);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-media quality`
Expected: FAIL, `ReceiveQuality` and `ReceiveQualitySet` are not defined.

- [ ] **Step 3: Implement the window**

Use a `BTreeSet<u32>` of extended sequences and `Option<u32> highest`. On `observe`:
extend the sequence with `extend_sequence(highest, seq)`. If the new value is more than
`QUALITY_WINDOW_SEQUENCES` above `highest`, clear the set and set the new value as both the
first entry and `highest`. Otherwise insert it, raise `highest` when needed, and drop entries
below `highest - (QUALITY_WINDOW_SEQUENCES - 1)`. Keep at most `MAX_QUALITY_SEQUENCES` entries.
`sample` computes `expected = highest - 1 - lowest + 1` over the retained window, with
`received = retained.len()` and `loss = (expected - received) * 1000 / expected`, saturating.
`expected` is always at least one when a sample exists. The set keeps a `BTreeMap<AuthorId,
ReceiveQuality>`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-media quality`
Expected: PASS, 8 tests.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-media/src/quality.rs crates/ovvc-media/src/lib.rs
git commit -m "Add the receive quality window"
```

---

### Task 2: Profile controller, common set and TOC parsing

**Files:**
- Modify: `crates/ovvc-media/src/quality.rs` (controller and policy)
- Modify: `crates/ovvc-media/src/codec.rs` (`common_profiles` and `profile_from_toc`)
- Modify: `crates/ovvc-media/src/lib.rs` (exports)
- Test: the two modules' unit tests

**Interfaces:**
- Consumes: `VoiceProfile`, `ProfileSet`, `PeerQuality`, `MediaError`.
- Produces:
  - `pub struct ProfilePolicy { pub down_permille: u16, pub up_permille: u16, pub down_hold_ms: u64, pub up_hold_ms: u64, pub min_dwell_ms: u64 }` with `Default` values 50, 10, 3000, 10000, 5000.
  - `pub struct ProfileController` with `new(allowed: ProfileSet, ceiling: VoiceProfile, policy: ProfilePolicy, now_ms: u64) -> Result<Self>`, `current() -> VoiceProfile`, `allowed() -> ProfileSet`, `set_allowed(allowed: ProfileSet, ceiling: VoiceProfile, now_ms: u64) -> Result<()>`, `observe(reports: &[PeerQuality], now_ms: u64) -> VoiceProfile`.
  - `pub fn common_profiles(profiles: impl IntoIterator<Item = ProfileSet>) -> ProfileSet`.
  - `pub fn profile_from_toc(toc: u8) -> VoiceProfile`.

- [ ] **Step 1: Write the failing tests**

Add controller tests using `ProfilePolicy { down_hold_ms: 100, up_hold_ms: 200, min_dwell_ms: 50, ..Default::default() }`:

```rust
#[test]
fn starts_at_the_best_allowed_profile() {
    let c = ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, ProfilePolicy::default(), 0).unwrap();
    assert_eq!(c.current(), VoiceProfile::Standard);
}

#[test]
fn drops_after_the_down_hold() {
    let mut c = ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
    let report = PeerQuality { sender: AuthorId([1; 32]), loss_permille: 80, received: 9, expected: 10 };
    assert_eq!(c.observe(&[report], 50), VoiceProfile::Standard);
    assert_eq!(c.observe(&[report], 150), VoiceProfile::Low);
}

#[test]
fn rises_after_the_up_hold() {
    let mut c = ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
    let bad = PeerQuality { sender: AuthorId([1; 32]), loss_permille: 80, received: 9, expected: 10 };
    c.observe(&[bad], 50);
    assert_eq!(c.observe(&[bad], 150), VoiceProfile::Low);
    let good = PeerQuality { loss_permille: 0, ..bad };
    assert_eq!(c.observe(&[good], 200), VoiceProfile::Low);
    assert_eq!(c.observe(&[good], 450), VoiceProfile::Standard);
}

#[test]
fn a_low_ceiling_never_rises() {
    let mut c = ProfileController::new(ProfileSet::ALL, VoiceProfile::Low, policy(), 0).unwrap();
    assert_eq!(c.current(), VoiceProfile::Low);
    let good = PeerQuality { sender: AuthorId([1; 32]), loss_permille: 0, received: 10, expected: 10 };
    assert_eq!(c.observe(&[good], 10_000), VoiceProfile::Low);
}

#[test]
fn an_empty_report_keeps_the_current_profile() {
    let mut c = ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
    assert_eq!(c.observe(&[], 10_000), VoiceProfile::Standard);
}

#[test]
fn a_narrower_allowed_set_clamps_down() {
    let mut c = ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
    c.set_allowed(ProfileSet::from(VoiceProfile::Low), VoiceProfile::Low, 10).unwrap();
    assert_eq!(c.current(), VoiceProfile::Low);
}

#[test]
fn an_empty_allowed_set_is_an_error() {
    assert!(ProfileController::new(ProfileSet::NONE, VoiceProfile::Standard, ProfilePolicy::default(), 0).is_err());
}
```

Add codec tests:

```rust
#[test]
fn common_profiles_intersects_every_member() {
    let common = common_profiles([ProfileSet::ALL, ProfileSet::from(VoiceProfile::Low)]);
    assert_eq!(common, ProfileSet::from(VoiceProfile::Low));
    assert_eq!(common_profiles([ProfileSet::STANDARD, ProfileSet::from(VoiceProfile::Low)]), ProfileSet::NONE);
}

#[test]
fn opus_toc_names_the_bandwidth() {
    assert_eq!(profile_from_toc(0x00), VoiceProfile::Low);       // SILK narrowband
    assert_eq!(profile_from_toc(0x78), VoiceProfile::Standard);  // hybrid fullband
    assert_eq!(profile_from_toc(0xE0), VoiceProfile::Standard);  // CELT fullband
    assert_eq!(profile_from_toc(0x40), VoiceProfile::Low);       // SILK wideband
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-media profile`
Expected: FAIL, `ProfileController`, `common_profiles` and `profile_from_toc` are not defined.

- [ ] **Step 3: Implement the controller and helpers**

Effective set is `allowed.intersection(ProfileSet::from(ceiling))`. `current` is the best profile in it. `observe` takes the highest `loss_permille` in the slice. Above `down_permille` starts `down_since`, below or equal to `up_permille` starts `up_since`, anything else clears both. When the relevant hold and `min_dwell_ms` have elapsed, move to the next lower or higher profile present in the effective set, reset both timers and update `last_change_ms`. `set_allowed` recomputes the effective set and moves `current` to the nearest allowed profile at or below the old one. `profile_from_toc` uses `toc >> 3`: configs 0 to 11 and 16 to 23 are `Low`, the rest are `Standard`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-media profile`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-media/src/quality.rs crates/ovvc-media/src/codec.rs crates/ovvc-media/src/lib.rs
git commit -m "Add the voice profile controller and TOC mapping"
```

---

### Task 3: Opus profile support and the engine ceiling

**Files:**
- Modify: `crates/ovvc-audio/src/codec.rs`
- Modify: `crates/ovvc-audio/src/backend.rs` (`EngineConfig.profile`)
- Modify: `crates/ovvc-audio/src/engine.rs`
- Modify: `crates/ovvc-audio/src/hub_mixer.rs` (encoder construction)
- Modify: `crates/ovvc-daemon/src/daemon.rs` (`engine_config`)
- Test: `crates/ovvc-audio/src/codec.rs` and `backend.rs` unit tests

**Interfaces:**
- Consumes: `VoiceProfile`, `AudioError`.
- Produces:
  - `OpusEncoder::new(sample_rate: u32, frame_ms: u16, profile: VoiceProfile) -> Result<Self>`.
  - `OpusEncoder::profile(&self) -> VoiceProfile`.
  - `OpusEncoder::set_profile(&mut self, profile: VoiceProfile) -> Result<()>`.
  - `OpusCodec::new(sample_rate: u32, frame_ms: u16, profile: VoiceProfile) -> Result<Self>`.
  - `OpusCodec::profile()` and `OpusCodec::set_profile()`.
  - `EngineConfig { pub profile_ceiling: VoiceProfile, ... }` replacing `bitrate_kbps`.

- [ ] **Step 1: Write the failing tests**

In `codec.rs`:

```rust
#[test]
fn the_low_profile_encodes_narrowband_and_decodes_at_48k() {
    let mut codec = OpusCodec::new(48_000, 20, VoiceProfile::Low).expect("codec");
    let input = sine(20, 1_000.0);
    let payload = codec.encode(&input).expect("encode");
    assert_eq!(profile_from_toc(payload[0]), VoiceProfile::Low);
    let output = codec.decode(&payload).expect("decode");
    assert_eq!(output.len(), 960);
    assert!(rms(&output) > 100.0);
}

#[test]
fn set_profile_changes_the_next_packet() {
    let mut codec = OpusCodec::new(48_000, 20, VoiceProfile::Standard).expect("codec");
    let input = sine(20, 1_000.0);
    assert_eq!(profile_from_toc(codec.encode(&input).unwrap()[0]), VoiceProfile::Standard);
    codec.set_profile(VoiceProfile::Low).unwrap();
    assert_eq!(profile_from_toc(codec.encode(&input).unwrap()[0]), VoiceProfile::Low);
    assert_eq!(codec.profile(), VoiceProfile::Low);
}

#[test]
fn the_codec2_profile_is_rejected() {
    assert!(OpusCodec::new(48_000, 20, VoiceProfile::Minimal).is_err());
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-audio codec`
Expected: FAIL, the constructor takes a bitrate, not a profile.

- [ ] **Step 3: Implement the profile path**

Replace the bitrate parameter with `VoiceProfile` in `OpusEncoder` and `OpusCodec`. Reject
`VoiceProfile::Minimal` with `AudioError::Config("Codec 2 is not implemented in this build")`.
Set `encoder.bitrate_bps = i32::from(profile.bitrate_kbps()) * 1_000`. For `Low`, set
`encoder.max_bandwidth = opus_pure::Bandwidth::Narrowband` and `encoder.force_bandwidth =
Some(opus_pure::Bandwidth::Narrowband)`. For `Standard`, set `max_bandwidth =
Bandwidth::Fullband` and `force_bandwidth = Some(Bandwidth::Fullband)`, so the packet TOC
always names the profile the sender chose. `set_profile` applies the same fields in
place and stores the profile. `OpusCodec::new` builds the decoder at 48 kHz regardless of the
profile. Replace `EngineConfig.bitrate_kbps` with `profile_ceiling: VoiceProfile` and default it
to `VoiceProfile::Standard`. `engine_config` in the daemon maps `settings.profile` to
`VoiceProfile::from_name` and stores it in `profile_ceiling`. In `start_rtc`, replace the
removed `audio.bitrate_kbps` field with `audio.profile_ceiling.bitrate_kbps()`, so SDP
advertises the ceiling profile.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-audio`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-audio/src/codec.rs crates/ovvc-audio/src/backend.rs crates/ovvc-audio/src/engine.rs crates/ovvc-audio/src/hub_mixer.rs crates/ovvc-daemon/src/daemon.rs
git commit -m "Encode the low voice profile as narrowband Opus"
```

---

### Task 4: Engine profile controller and stats

**Files:**
- Modify: `crates/ovvc-audio/src/backend.rs` (`allowed_profiles`, `profile_ceiling`)
- Modify: `crates/ovvc-audio/src/engine.rs`
- Modify: `crates/ovvc-audio/src/service.rs`
- Test: `crates/ovvc-audio/src/engine.rs`

**Interfaces:**
- Consumes: `ProfileController`, `ProfilePolicy`, `PeerQuality`, `ReceiveQualitySet`.
- Produces:
  - `EngineConfig { pub allowed_profiles: ProfileSet, ... }`, with `profile_ceiling` from Task 3.
  - `AudioEngine::profile(&self) -> VoiceProfile`.
  - `AudioEngine::observe_quality(&mut self, reports: &[PeerQuality], now_ms: u64) -> VoiceProfile`.
  - `AudioEngine::set_profiles(&mut self, allowed: ProfileSet, ceiling: VoiceProfile, now_ms: u64) -> Result<()>`.
  - `AudioEngine::quality_reports(&self) -> Vec<PeerQuality>`.
  - `AudioStats { pub profile: VoiceProfile, pub allowed_profiles: ProfileSet, pub downlink_profile: Option<VoiceProfile>, pub quality: Vec<PeerQuality>, ... }`.
  - `AudioCommand::Quality { reports: Vec<PeerQuality>, now_ms: u64 }` and `AudioCommand::SetProfiles { allowed: ProfileSet, ceiling: VoiceProfile, now_ms: u64 }`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn quality_reports_move_the_encoder_and_the_stats() {
    let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
    assert_eq!(engine.profile(), VoiceProfile::Standard);
    let report = PeerQuality { sender: AUTHOR, loss_permille: 80, received: 9, expected: 10 };
    let profile = engine.observe_quality(&[report], 4_000);
    assert_eq!(profile, VoiceProfile::Low);
    assert_eq!(engine.profile(), VoiceProfile::Low);
    assert_eq!(engine.stats().profile, VoiceProfile::Low);
}

#[test]
fn a_narrower_allowed_set_clamps_the_engine() {
    let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
    engine.set_profiles(ProfileSet::from(VoiceProfile::Low), VoiceProfile::Low, 1).unwrap();
    assert_eq!(engine.profile(), VoiceProfile::Low);
}

#[test]
fn the_engine_quality_window_counts_received_audio() {
    let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
    for seq in 0..10 { engine.receive(&packet(seq)).unwrap(); }
    let reports = engine.quality_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].received, 10);
    assert_eq!(reports[0].expected, 10);
}

#[test]
fn a_deafened_engine_stops_and_resets_its_quality_window() {
    let mut engine = engine(NullBackend::with_tone(config(), 1_000.0));
    for seq in 0..10 { engine.receive(&packet(seq)).unwrap(); }
    engine.set_deafened(true).unwrap();
    for seq in 10..20 { engine.receive(&packet(seq)).unwrap(); }
    assert_eq!(engine.quality_reports().len(), 0);
    engine.set_deafened(false).unwrap();
    engine.receive(&packet(20)).unwrap();
    let reports = engine.quality_reports();
    assert_eq!(reports[0].expected, 1);
    assert_eq!(reports[0].loss_permille, 0);
}
```

Use the existing `config()` helper, setting `allowed_profiles: ProfileSet::ALL` and
`profile_ceiling: VoiceProfile::Standard` in it.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-audio engine`
Expected: FAIL, `observe_quality` and `stats().profile` do not exist.

- [ ] **Step 3: Implement the engine path**

`AudioEngine` owns `controller: ProfileController`, `profile: VoiceProfile` and `quality:
ReceiveQualitySet`. `new` builds the controller from `allowed_profiles` and `profile_ceiling`
with `ProfilePolicy::default()` and `now_ms = 0`, then creates the codec at the controller's
current profile. `receive` calls `quality.observe(packet.author, packet.seq)` after the
deafened check and before the jitter buffer. `set_deafened(true)` calls `quality.reset()`.
`observe_quality` calls the controller and applies `set_profile` when it changes.
`set_profiles` calls `controller.set_allowed` and applies the result. `PeerStream` gains
`last_profile: VoiceProfile`, set from `profile_from_toc(payload[0])` on each successful
decode. `EngineStats` gains `profile`, `allowed_profiles`, `downlink_profile` (the lowest
`last_profile` among peers decoded since the previous sample) and `quality`, filled in
`stats()`. `AudioStats` copies all four. The service handles the two new commands by calling
the engine methods. `EngineConfig::validate` rejects an empty effective set with
`AudioError::Config`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-audio`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-audio/src/backend.rs crates/ovvc-audio/src/engine.rs crates/ovvc-audio/src/service.rs
git commit -m "Adapt the engine encoder from quality reports"
```

---

### Task 5: Hub mixer per-listener profiles

**Files:**
- Modify: `crates/ovvc-audio/src/hub_mixer.rs`
- Test: `crates/ovvc-audio/src/hub_mixer.rs`

**Interfaces:**
- Consumes: `ProfileController`, `ProfilePolicy`, `PeerQuality`, `ReceiveQualitySet`, `VoiceProfile`.
- Produces:
  - `HubMixer::observe_listener_quality(&mut self, listener: AuthorId, report: &PeerQuality, now_ms: u64) -> Result<Option<VoiceProfile>>`.
  - `HubMixer::set_allowed_profiles(&mut self, allowed: ProfileSet, ceiling: VoiceProfile, now_ms: u64) -> Result<()>`.
  - `HubMixer::quality_reports(&self) -> Vec<PeerQuality>`.
  - `ListenerStats { pub profile: VoiceProfile, ... }`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn one_weak_listener_moves_only_that_encoder() {
    let mut mixer = HubMixer::new(hub(), &config()).expect("mixer");
    mixer.add_listener(weak).unwrap();
    mixer.add_listener(strong).unwrap();
    assert_eq!(mixer.listener_stats(weak).unwrap().profile, VoiceProfile::Standard);
    let report = PeerQuality { sender: hub(), loss_permille: 80, received: 9, expected: 10 };
    assert_eq!(mixer.observe_listener_quality(weak, &report, 150).unwrap(), Some(VoiceProfile::Low));
    assert_eq!(mixer.listener_stats(weak).unwrap().profile, VoiceProfile::Low);
    assert_eq!(mixer.listener_stats(strong).unwrap().profile, VoiceProfile::Standard);
}

#[test]
fn the_hub_quality_window_reports_leaf_loss() {
    let mut mixer = HubMixer::new(hub(), &config()).expect("mixer");
    for seq in [0, 2, 3] { mixer.receive(leaf, seq, vec![1, 2, 3]); }
    let reports = mixer.quality_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].expected, 4);
    assert_eq!(reports[0].received, 3);
}

#[test]
fn a_removed_listener_returns_at_the_default_profile() {
    let mut mixer = HubMixer::new(hub(), &config()).expect("mixer");
    mixer.add_listener(weak).unwrap();
    let report = PeerQuality { sender: hub(), loss_permille: 80, received: 9, expected: 10 };
    mixer.observe_listener_quality(weak, &report, 150).unwrap();
    assert_eq!(mixer.listener_stats(weak).unwrap().profile, VoiceProfile::Low);
    assert!(mixer.remove_listener(weak));
    mixer.add_listener(weak).unwrap();
    assert_eq!(mixer.listener_stats(weak).unwrap().profile, VoiceProfile::Standard);
}
```

Use the existing test helpers for `config()`, `hub()`, `leaf`, `weak` and `strong` names if
they exist, otherwise define local authors such as `AuthorId([0x21; 32])`.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-audio hub_mixer`
Expected: FAIL, `observe_listener_quality` and `ListenerStats.profile` do not exist.

- [ ] **Step 3: Implement the mixer path**

`ListenerSink` gains `controller: ProfileController` and `profile: VoiceProfile`.
`add_listener` builds the controller from `config.allowed_profiles` and
`config.profile_ceiling` and creates the encoder at its current profile. `observe_listener_quality`
feeds the single report to that listener's controller, applies `set_profile` when it changes,
and returns the new profile. `set_allowed_profiles` updates every listener controller and
clamps their encoders. `HubMixer` gains `quality: ReceiveQualitySet`, `receive` observes
`(author, seq)`, and `quality_reports` returns the samples. `ListenerStats` gains `profile`.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-audio hub_mixer`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-audio/src/hub_mixer.rs
git commit -m "Adapt each star listener downlink separately"
```

---

### Task 6: Quality and profile control frames

**Files:**
- Modify: `crates/ovvc-control/src/frame.rs`
- Modify: `crates/ovvc-control/src/session.rs` (heartbeat patterns)
- Modify: `crates/ovvc-control/src/lib.rs` (version history comment)
- Modify: `crates/ovvc-daemon/src/control_hub.rs` (heartbeat construction)
- Modify: `crates/ovvc-daemon/src/daemon.rs` (heartbeat test fixtures)
- Test: `crates/ovvc-control/src/frame.rs`

**Interfaces:**
- Consumes: `ovvc_media::{PeerQuality, VoiceProfile}`.
- Produces:
  - `ControlKind::VoiceQuality { channel_id: ChannelId, window_ms: u16, reports: Vec<PeerQuality> }`.
  - `ControlKind::VoiceHeartbeat { channel_id: ChannelId, profile: VoiceProfile }`.
  - `pub const CONTROL_VERSION: u16 = 10;`
  - `pub const MAX_VOICE_QUALITY_REPORTS: usize = 64;`
  - `pub const MIN_QUALITY_WINDOW_MS: u16 = 1_000;`
  - `pub const MAX_QUALITY_WINDOW_MS: u16 = 10_000;`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn a_quality_frame_round_trips_and_names_its_channel() {
    let frame = signed(ControlKind::VoiceQuality {
        channel_id: CHANNEL,
        window_ms: 2_000,
        reports: vec![PeerQuality { sender: AUTHOR, loss_permille: 40, received: 48, expected: 50 }],
    });
    frame.verify().expect("verify");
    assert_eq!(frame.kind.voice_channel(), Some(CHANNEL));
    assert_eq!(CONTROL_VERSION, 10);
}

#[test]
fn a_quality_frame_refuses_bad_values() {
    for reports in [
        vec![PeerQuality { sender: AUTHOR, loss_permille: 1_001, received: 1, expected: 1 }],
        vec![PeerQuality { sender: AUTHOR, loss_permille: 0, received: 2, expected: 1 }],
    ] {
        let err = ControlKind::VoiceQuality { channel_id: CHANNEL, window_ms: 2_000, reports };
        assert!(validate_kind(&err).is_err());
    }
    assert!(validate_kind(&ControlKind::VoiceQuality { channel_id: CHANNEL, window_ms: 10, reports: vec![] }).is_err());
    let repeated = vec![PeerQuality { sender: AUTHOR, loss_permille: 0, received: 1, expected: 1 }; 2];
    assert!(validate_kind(&ControlKind::VoiceQuality { channel_id: CHANNEL, window_ms: 2_000, reports: repeated }).is_err());
}

#[test]
fn a_heartbeat_carries_the_source_profile() {
    let frame = signed(ControlKind::VoiceHeartbeat { channel_id: CHANNEL, profile: VoiceProfile::Low });
    frame.verify().expect("verify");
    assert_eq!(frame.kind.voice_channel(), Some(CHANNEL));
}
```

Use the module's existing `signed` helper and constants if present, otherwise build a frame
with `ControlFrame::sign_at` and a fixed identity and timestamp.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-control frame`
Expected: FAIL, the variants and constants do not exist.

- [ ] **Step 3: Implement the frames**

Append `VoiceQuality` at the end of `ControlKind` and add `profile` to `VoiceHeartbeat`.
`validate_kind` checks the window bounds, `reports.len() <= MAX_VOICE_QUALITY_REPORTS`, each
`loss_permille <= 1000`, `received <= expected`, `expected <= 4096`, a non-zero sender and no
duplicate senders. Add `VoiceQuality` to `voice_channel()`. Bump `CONTROL_VERSION` to 10 and
extend the version comment. Update every `VoiceHeartbeat` construction and pattern in
`session.rs`, `control_hub.rs`, `daemon.rs` and the tests with a profile, using
`VoiceProfile::Standard` where the test does not care.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-control`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-control/src/frame.rs crates/ovvc-control/src/session.rs crates/ovvc-control/src/lib.rs
git commit -m "Carry quality reports and the source profile in control frames"
```

---

### Task 7: Configuration ceiling and RTC floor

**Files:**
- Modify: `crates/ovvc-config/src/config.rs`
- Modify: `crates/ovvc-rtc/src/config.rs`
- Test: the two modules' unit tests

**Interfaces:**
- Produces: `AudioConfig::validate` rejecting `voice-minimal`, and `MIN_BITRATE_KBPS = 6`.

- [ ] **Step 1: Write the failing tests**

In `config.rs`:

```rust
#[test]
fn voice_minimal_is_rejected_with_the_codec2_message() {
    let mut config = Config::default();
    config.audio.profile = "voice-minimal".to_string();
    let error = config.validate().expect_err("minimal has no backend");
    assert!(error.to_string().contains("Codec 2"), "{error}");
}

#[test]
fn voice_low_is_accepted_as_a_ceiling() {
    let mut config = Config::default();
    config.audio.profile = "voice-low".to_string();
    assert!(config.validate().is_ok());
}
```

In `ovvc-rtc/src/config.rs`:

```rust
#[test]
fn six_kbps_is_accepted() {
    let config = RtcConfig { audio_bitrate_kbps: 6, ..RtcConfig::default() };
    assert!(config.validate().is_ok());
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-config voice_minimal && cargo test -p ovvc-rtc six_kbps`
Expected: FAIL.

- [ ] **Step 3: Implement the limits**

In `AudioConfig::validate`, after the profile membership check, return an error when the
profile is `"voice-minimal"` with a message that names the missing Codec 2 backend. Set
`MIN_BITRATE_KBPS` to 6. Keep `AUDIO_PROFILES` unchanged so a hand-written file gets the
specific message instead of an unknown value.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-config && cargo test -p ovvc-rtc`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-config/src/config.rs crates/ovvc-rtc/src/config.rs
git commit -m "Reject the missing Codec 2 tier and accept a 6 kbps call"
```

---

### Task 8: Daemon quality path

**Files:**
- Modify: `crates/ovvc-daemon/src/daemon.rs`
- Modify: `crates/ovvc-daemon/src/control_hub.rs`
- Modify: `crates/ovvc-daemon/src/main.rs`
- Test: `crates/ovvc-daemon/src/daemon.rs` and `control_hub.rs` unit tests

**Interfaces:**
- Consumes: `PeerQuality`, `AudioCommand::Quality`, `HubMixer::observe_listener_quality`.
- Produces:
  - `AudioCall { quality: Vec<PeerQuality>, last_quality_sent_ms: u64, ... }`.
  - `fn local_quality_reports(local: AuthorId, reports: &[PeerQuality]) -> Vec<PeerQuality>`.
  - `Daemon::voice_quality_control(&self) async`.
  - `Daemon::handle_voice_quality(&self, guild_id, channel_id, reporter: AuthorId, reports: &[PeerQuality], now: u64) async`.
  - `ControlHub::voice_quality(&mut self, guild_id, channel_id, members: &[AuthorId], reports: Vec<PeerQuality>) -> Result<Option<ControlFrame>, ControlError>`.

- [ ] **Step 1: Write the failing tests**

In `daemon.rs` unit tests:

```rust
#[test]
fn local_quality_reports_drop_foreign_senders() {
    let local = AuthorId([1; 32]);
    let reports = vec![
        PeerQuality { sender: local, loss_permille: 40, received: 48, expected: 50 },
        PeerQuality { sender: AuthorId([9; 32]), loss_permille: 80, received: 9, expected: 10 },
    ];
    let kept = local_quality_reports(local, &reports);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].sender, local);
}
```

In `control_hub.rs` unit tests:

```rust
#[test]
fn a_quality_frame_is_signed_for_the_call_session() {
    let mut hub = test_hub();
    let reports = vec![PeerQuality { sender: AuthorId([1; 32]), loss_permille: 40, received: 48, expected: 50 }];
    let frame = hub.voice_quality(GUILD, CHANNEL, &members(), reports).expect("sign").expect("frame");
    assert_eq!(frame.session_id, SessionId::for_voice_channel(GUILD, CHANNEL));
    assert!(matches!(frame.kind, ControlKind::VoiceQuality { .. }));
}
```

Adapt the helper names to the ones already in those test modules.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-daemon quality`
Expected: FAIL, the helper and method do not exist.

- [ ] **Step 3: Implement the quality path**

Add `quality` and `last_quality_sent_ms` to `AudioCall`. In `handle_audio_event`, copy
`stats.quality` into the call. Add `local_quality_reports`. Add `voice_quality_control` that
locks `self.audio`, skips calls with an empty report or a send younger than 2 seconds, calls
`hub.voice_quality`, broadcasts the frame and updates `last_quality_sent_ms`. Spawn a
`quality_tick` task in `main.rs` every 2 seconds. In `apply_remote_control`, after the
`on_remote` success, match `VoiceQuality`, call `local_quality_reports` with the local author
and call `handle_voice_quality` with the frame author as the reporter. That method sends
`AudioCommand::Quality` to a non-hub call, and calls
`HubMixer::observe_listener_quality(reporter, report, now)` for a hub call. `ControlHub::voice_quality`
uses the private `sign` helper and returns the frame without applying it, because the frame
changes no session state.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-daemon`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-daemon/src/daemon.rs crates/ovvc-daemon/src/control_hub.rs crates/ovvc-daemon/src/main.rs
git commit -m "Send and apply voice quality reports"
```

---

### Task 9: Daemon profile plumbing

**Files:**
- Modify: `crates/ovvc-daemon/src/daemon.rs`
- Modify: `crates/ovvc-daemon/src/control_hub.rs`
- Test: `crates/ovvc-daemon/src/daemon.rs` unit tests

**Interfaces:**
- Consumes: `common_profiles`, `ProfileSet`, `VoiceProfile`, `AudioCommand::SetProfiles`, `HubMixer::set_allowed_profiles`.
- Produces:
  - `AudioCall { profile: VoiceProfile, ... }`.
  - `fn allowed_profiles(members: impl IntoIterator<Item = ProfileSet>, ceiling: VoiceProfile) -> ProfileSet`.
  - `fn engine_config(config: &ovvc_config::Config, allowed: ProfileSet) -> Result<EngineConfig, String>`.
  - `ControlHub::heartbeat(&mut self, now: u64, profiles: &HashMap<(GuildId, ChannelId), VoiceProfile>) -> Result<Vec<ControlFrame>, ControlError>`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn the_allowed_set_is_the_roster_intersection_with_the_ceiling() {
    let allowed = allowed_profiles(
        [ProfileSet::ALL, ProfileSet::from(VoiceProfile::Low)],
        VoiceProfile::Standard,
    );
    assert_eq!(allowed, ProfileSet::from(VoiceProfile::Low));
}

#[test]
fn a_low_ceiling_removes_standard_from_the_allowed_set() {
    let allowed = allowed_profiles([ProfileSet::ALL], VoiceProfile::Low);
    assert!(!allowed.contains(VoiceProfile::Standard));
    assert!(allowed.contains(VoiceProfile::Low));
}

#[test]
fn a_minimal_only_roster_has_no_allowed_profile() {
    let allowed = allowed_profiles(
        [ProfileSet::from(VoiceProfile::Minimal)],
        VoiceProfile::Standard,
    );
    assert_eq!(allowed, ProfileSet::NONE);
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-daemon allowed`
Expected: FAIL, `allowed_profiles` does not exist.

- [ ] **Step 3: Implement the profile plumbing**

Add `profile` to `AudioCall` and copy `stats.profile` in `handle_audio_event`. Add
`allowed_profiles` and change `engine_config` to take the allowed set and set both
`allowed_profiles` and `profile_ceiling` in `EngineConfig`. Update the audio probe and
`start_rtc` call sites to pass `ProfileSet::ALL`, because the ceiling still limits them. In
`start_audio`, compute the set from the call snapshot, pass it to `engine_config`, and store
the starting profile. In
`reconcile_audio`, recompute the set on roster changes and send `AudioCommand::SetProfiles`
when it changes. In `reconcile_hub_mixer`, call `HubMixer::set_allowed_profiles` with the same
set. Advertise `ProfileSet` `Standard | Low` at every `VoiceJoin` construction. In
`heartbeat_control`, gather `(guild, channel) -> profile` from `self.audio` and pass it to
`hub.heartbeat`; `ControlHub::heartbeat` puts the value into each `VoiceHeartbeat`, defaulting
to the call's negotiated profile when the audio map has no entry. Update every `heartbeat`
call in the `control_hub.rs` tests with an empty profile map.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-daemon`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-daemon/src/daemon.rs crates/ovvc-daemon/src/control_hub.rs
git commit -m "Plumb the allowed voice profile set through the daemon"
```

---

### Task 10: IPC stats and frontend display

**Files:**
- Modify: `crates/ovvc-media/src/call.rs` (`VoiceAudioStats` fields)
- Modify: `crates/ovvc-ipc/src/types.rs` (protocol constants and history)
- Modify: `crates/ovvc-daemon/src/daemon.rs` (fill the new fields in the stats constructor)
- Modify: `crates/ovvc-gui/src/state.rs` (fixtures)
- Modify: `crates/ovvc-gui/src/ui.rs` (expert line)
- Modify: `crates/ovvc-tui/src/app/voice.rs` (voice view)
- Test: `crates/ovvc-ipc/src/types.rs`, `ovvc-gui/tests/render.rs`, `ovvc-tui` unit tests

**Interfaces:**
- Produces:
  - `VoiceAudioStats { pub profile: VoiceProfile, pub allowed_profiles: ProfileSet, pub downlink_profile: Option<VoiceProfile>, ... }`.
  - `IPC_PROTOCOL = "10.0"`, `IPC_VERSION = 26`.

- [ ] **Step 1: Write the failing tests**

In `ovvc-ipc/src/types.rs`:

```rust
#[test]
fn the_audio_profile_fields_are_in_protocol_10() {
    assert_eq!(IPC_PROTOCOL, "10.0");
    assert_eq!(IPC_VERSION, 26);
}
```

In `ovvc-gui/tests/render.rs`, extend the expert voice test to assert the rendered text
contains `profile=voice-standard` and `downlink=voice-standard`. Use the existing
`visible_texts` helper and a `VoiceAudioStats` fixture with those fields.

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test -p ovvc-ipc the_audio_profile_fields && cargo test -p ovvc-gui --test render profile`
Expected: FAIL.

- [ ] **Step 3: Implement the fields and the display**

Add the three fields to `VoiceAudioStats`. The engine already fills `profile`,
`allowed_profiles` and `downlink_profile` in Task 4, and the daemon's stats constructor copies
them from `AudioStats`. In the GUI expert block, add `profile={} downlink={}` to the existing
audio line.
In the TUI, add the same two values to `media_quality`. Bump the IPC constants and append the
history entry that names the `VoiceAudioStats` shape change and the reason for the major
bump. Update every `VoiceAudioStats` literal in the workspace with the new fields, using
`VoiceProfile::Standard`, `ProfileSet::STANDARD` and `None` in fixtures.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test -p ovvc-ipc && cargo test -p ovvc-gui --test render && cargo test -p ovvc-tui`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-media/src/call.rs crates/ovvc-ipc/src/types.rs crates/ovvc-gui/src/state.rs crates/ovvc-gui/src/ui.rs crates/ovvc-tui/src/app/voice.rs crates/ovvc-gui/tests/render.rs
git commit -m "Show the source and downlink voice profiles"
```

---

### Task 11: Two-daemon low-profile call

**Files:**
- Create: `crates/ovvc-daemon/tests/voice_low_e2e.rs`
- Test: the new file

**Interfaces:**
- Consumes: the `DaemonProcess` harness in `crates/ovvc-daemon/tests/support`, the null audio backend and the test tone.
- Produces: a real two-process proof that a Low sender is decoded at 48 kHz on the other daemon.

- [ ] **Step 1: Write the failing test**

Model the file on `crates/ovvc-daemon/tests/udp_audio_e2e.rs`. Start daemon A with
`profile = "voice-low"` and daemon B with `profile = "voice-standard"`, both on the null
backend with the 440 Hz tone. Join one voice channel and wait for both `VoiceAudio` events.
Assert A's `stats.profile == VoiceProfile::Low`, B's `stats.downlink_profile ==
Some(VoiceProfile::Low)`, B's `stats.decode_errors == 0`, and B's `stats.played > 0`.

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test -p ovvc-daemon --test voice_low_e2e`
Expected: FAIL, the file does not exist.

- [ ] **Step 3: Implement the test**

Reuse `DaemonProcess`, the IPC helpers and the wait loop from `udp_audio_e2e.rs`. Keep the
test serial with the existing `SERIAL` mutex pattern and use the same shutdown budget. Do not
add a production-only test hook.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test -p ovvc-daemon --test voice_low_e2e`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ovvc-daemon/tests/voice_low_e2e.rs
git commit -m "Prove a low-profile sender crosses a real two-daemon call"
```

---

### Task 12: Documentation and full verification

**Files:**
- Modify: `docs/MEDIA.md`
- Modify: `docs/PROTOCOL.md`
- Modify: `CHANGELOG.md`
- Modify: `docs/ROADMAP.md`

- [ ] **Step 1: Update the media and protocol documents**

In `docs/MEDIA.md`, replace the "lower tiers are types for future work" paragraph with the
shipped rule: Standard and Low are Opus, Low is narrowband at 6 kbps, each sender chooses from
signed loss reports, the hub chooses per listener, and Codec 2 is still absent. In
`docs/PROTOCOL.md`, bump the control version to 10, describe `VoiceQuality` and the heartbeat
profile, and bump the IPC protocol to 10.0. In `CHANGELOG.md`, add the lower profile, the
quality frame, the config error and the protocol bumps under Added and Changed. In
`docs/ROADMAP.md`, mark the lower voice profile item as shipped and leave Codec 2, IPv6,
key confirmation and hub recovery open.

- [ ] **Step 2: Run the full local verification**

Run: `cargo fmt --all -- --check`
Run: `cargo clippy --workspace --all-targets -- -D warnings`
Run: `cargo test --workspace --locked`
Expected: all pass, no SIGSEGV, no new ignored tests.

- [ ] **Step 3: Run the Windows MSVC cross-check**

Run: `cargo check --target x86_64-pc-windows-msvc --workspace --all-targets --locked`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git add docs/MEDIA.md docs/PROTOCOL.md docs/ROADMAP.md CHANGELOG.md
git commit -m "Document the adaptive voice profiles"
```
