# Courier envelope for packet radios

Date: 2026-12-11
Status: implemented on the `courier-media` branch in `crates/ovvc-media/src/`.
Simulated evidence only; no radio hardware has run it.

## Intent

Phase 3.5 adds the low-bandwidth transport tiers. Voice and interactive text
need a continuous stream; LoRa and BLE do not provide one. They are packet
radios: a fragment is a small datagram, the radio is off most of the time under
a duty cycle, and a lost datagram is gone. Modelling them as a libp2p stream
would hide all of that behind a byte pipe that does not exist.

This pass builds the media-side foundation of that tier and nothing else:

* a store-and-forward envelope that carries bounded payloads and fragments
  them deterministically;
* reassembly that tolerates reordering and duplicates and refuses an
  incomplete or contradictory set by name;
* acknowledgement, retry and expiry bookkeeping;
* a duty-cycle pacer that returns send instants instead of sleeping;
* the five bandwidth profiles and two byte-budget helpers;
* a seeded link emulator that models store-and-forward.

It is deliberately not a `Transport` plugin, not wired to the daemon, and it
does not select a codec.

## Shapes

`crates/ovvc-media/src/courier.rs`:

| Type | Purpose |
| --- | --- |
| `CourierPayload` | `PayloadId(u64)` plus opaque bytes, capped at `MAX_PAYLOAD_BYTES` (256 KiB). |
| `CourierBundle` | `BundleId([u8; 16])`, absolute `deadline_ms`, ordered payloads. Encoded length capped at `MAX_BUNDLE_BYTES` (1 MiB), payload count at `MAX_PAYLOADS` (8192). |
| `CourierFragment` | `bundle_id`, `index`, `count`, bytes and a CRC-32 (IEEE) checksum over the bytes. |
| `CourierReassembler` | One bundle's fragments in a `BTreeMap<u32, Vec<u8>>`; accepts any order, ignores byte-identical duplicates, errors on a conflicting index. |
| `CourierReceiver` | Many bundles at once, bounded to `MAX_PENDING_BUNDLES` (64) half-assembled, and remembers completed ids so a retransmitted bundle is not delivered twice. |
| `CourierOutbox` | Staged bundles, acknowledgement, retry and expiry reporting. |
| `CourierPacer` | Average byte budget plus `DutyCycle`; returns the next send instant. |

The bundle encoding is hand-written and canonical: `version(1) | id(16) |
deadline(8) | count(2)` then `payload_id(8) | len(4) | bytes` per payload, all
big-endian. Deterministic fragmentation splits that stream into fixed-size
chunks; index 0 is the first chunk and every chunk but the last is exactly the
requested size. `DEFAULT_FRAGMENT_BYTES` is 128, which leaves room for a
LoRa-style MTU in a real radio driver; `MAX_FRAGMENT_BYTES` is 4096.

Payloads are opaque. There is no compression, no delta encoding and no zstd in
this module. If the roadmap's delta/zstd step lands, it runs before
`CourierBundle::new` and the envelope does not change.

### Acceptance rules

* Cap: encoded bundle above 1 MiB, a payload above 256 KiB, more than 8192
  payloads, or more than 65535 fragments are refused at construction.
* Reordering: fragments are keyed by index, so arrival order is irrelevant.
* Duplicates: same index and same bytes is `AcceptOutcome::Duplicate` and is
  ignored; the reassembler's byte total does not grow.
* Mismatch: bytes already held at an index are never overwritten.
  `FragmentConflict` is returned instead. A fragment with a checksum that does
  not match its bytes is `ChecksumMismatch`; a different `count` is
  `CountMismatch`; an index at or above `count` is `IndexOutOfRange`.
* Incomplete: `assemble()` returns `Incomplete { received, expected }` rather
  than a short or padded bundle.

### Acknowledgement and expiry

`CourierBundle::deadline_ms` is an absolute instant on the caller's monotonic
clock. `CourierOutbox::acknowledge` marks a bundle delivered. `retry` re-cuts an
unacknowledged, unexpired bundle and returns `None` once the deadline has
passed, so a retry cannot resurrect work the deadline already closed.
`expire(now)` removes every unacknowledged bundle whose deadline has passed and
returns `ExpiredBundle { bundle_id, deadline_ms, retries }`. An expired bundle
is reported; it is never dropped silently.

## Pacing

`CourierPacer::new(budget_bytes_per_second, duty)` takes an average byte budget
and a `DutyCycle { on_ms, off_ms }`. A full period releases `budget * period`
bytes, and those bytes may only go out during the `on` phase. So a 250 bps
(31 B/s) budget at 1% duty (1000 ms on, 99 000 ms off) releases 3100 bytes per
100 s window, which implies a ~24.8 kbps burst during the 1 s on phase.

`schedule(now_ms, bytes)` reserves the bytes and returns the earliest instant
they may leave. It never sleeps. It also never moves backwards: a caller that
schedules many fragments from the same `now_ms` fills the open window and is
then pushed into the next one, which is what a real burst looks like.
`schedule_next_window` starts from the following window and is what the
emulator uses for a retry. A fragment larger than a window's budget is
`FragmentTooLargeForWindow`; the pacer does not silently split it, because a
fragment is one datagram.

## Link emulator

`crates/ovvc-media/src/emulator.rs`:

`LinkConfig { bandwidth_bps, base_latency_ms, jitter_ms, loss_percent, duty }`
plus a seed. `CourierLink::submit` queues a fragment at the pacer's next
instant; `poll(now)` transmits everything whose instant has passed and returns
the fragments that have arrived, sorted by arrival instant. Jitter makes that
arrival order differ from index order, which is where reordering is exercised.

Loss is a uniform percentage roll per send attempt. A dropped fragment is not
lost: it is re-queued for the next duty window and counted in
`LinkStats::retried`. `abandoned` only increments if a fragment cannot fit any
window at all, which is a configuration error rather than a medium event.

Randomness is SplitMix64 seeded from the caller's `u64`. Two runs with the same
seed and submission order produce byte-identical output, so a convergence run
can be replayed.

## Bandwidth profiles

`crates/ovvc-media/src/bandwidth.rs` has exactly five entries:

| profile | wire bps | continuous link | caller decides |
| --- | --- | --- | --- |
| `voice-standard` | 9 000–14 000 | yes | no |
| `voice-low` | 7 000–8 000 | yes | no |
| `voice-minimal` | 1 300–3 600 | yes | **yes** |
| `text-interactive` | 1 000–2 000 | yes | no |
| `text-courier` | 250–500 | no | **yes** |

`wire_bytes(profile, duration)` returns a `ByteBudget { min, max }` from the
nominal bitrate range. `fits(link_bps)` is the conservative test (the link must
carry the profile's maximum); `fits_at_minimum` says only the floor fits.

`voice-minimal` and `text-courier` are marked `caller_decides`. This module
does not choose a codec, does not decide that robotic PTT voice or a
minutes-long text delay is acceptable, and does not apply a default profile.

## Evidence

A scratch example (`crates/ovvc-media/examples/courier_sim.rs`) was run and then
deleted. It uses the public API only. Transcript, reproduced identically on two
runs:

```
== 1. text convergence at 250 bps / 1% duty cycle ==
events: 40, payload bytes: 20480, encoded bytes: 20987
pacer: 31 B/s average, 1.0% duty, 3100 B per window
fragments: 164, attempts: 164, dropped: 0, retries: 0
converged at 601500 ms (601 s ≈ 10.0 min simulated), duplicates ignored: 165
byte-identical reassembly: true, 40 payloads, 164 fragments

== 2. 10% loss with jitter and reordering ==
events: 10, encoded: 5267 B, fragments: 42
attempts: 47, delivered: 42, dropped: 5, retries: 5, abandoned: 0
out-of-order arrivals: 2 of 42 fragments accepted
converged at 45900 ms (45 s simulated)
byte-identical reassembly: true

== 3. expiry ==
staged, pending: 1
retry before deadline: 1 fragment(s)
retry after deadline: false
expire(6000) -> 1 report(s): id 33333333333333333333333333333333 deadline 5000 retries 1
pending after expiry: 0

== 4. incomplete and mismatched sets are refused ==
receiver holds 1 pending bundle(s) before the last fragment
missing last fragment -> Err(Incomplete { received: 17, expected: 18 })
bit flip -> Err(ChecksumMismatch { index: 0, expected: 4188002664, actual: 97327504 })
conflicting bytes at index 0 -> Err(FragmentConflict { index: 0 })
mismatched count -> Err(CountMismatch { expected: 18, actual: 19 })
5 x 256 KiB bundle -> Some(BundleTooLarge(1310807))

== 5. profile accounting over 60 s ==
text-courier         250-500   bps  bytes:   1875-3750    continuous: false caller decides: true  fits 250: false at 250: true  fits 3000: true
text-interactive    1000-2000  bps  bytes:   7500-15000   continuous: true  caller decides: false fits 250: false at 250: false fits 3000: true
voice-minimal       1300-3600  bps  bytes:   9750-27000   continuous: true  caller decides: true  fits 250: false at 250: false fits 3000: false
voice-low           7000-8000  bps  bytes:  52500-60000   continuous: true  caller decides: false fits 250: false at 250: false fits 3000: false
voice-standard      9000-14000 bps  bytes:  67500-105000  continuous: true  caller decides: false fits 250: false at 250: false fits 3000: false
note: text-courier fits a 250 bps link only at its nominal floor (250 <= 250 < 500)
```

Reading the numbers:

* 20 480 bytes of payload plus 507 bytes of envelope at 31 B/s averages
  669 s; the pacer delivers it in 7 windows of 100 s, so the simulated
  convergence is **601.5 s (10.0 min)** including the 1.5 s first-hop latency.
* With 10% loss, 47 attempts delivered 42 distinct fragments, 5 were dropped
  and all 5 were retried in a later window; 2 arrivals were out of index order.
  Nothing was abandoned and the reassembly stayed byte-identical.
* `text-courier` over 60 s is 1875–3750 bytes and fits a 250 bps link only at
  its floor (its maximum nominal rate is 500 bps). `voice-standard` over 60 s is
  67 500–105 000 bytes and does not fit 250 bps or 3 000 bps; it needs the
  9–14 kbps tier.

## What is not wired

* Nothing calls these types from the daemon, `ovvc-net`, `ovvc-store` or the
  control plane. There is no `Courier` extension point yet, no event batching,
  no signing over the bundle bytes and no peer selection.
* The store-and-forward queue is in memory and per-process. A restart loses
  pending bundles.
* `CourierOutbox` tracks state but does not drive the emulator or a radio; the
  caller runs the clock and moves the fragments.
* No compression, no delta encoding, no fragment-level encryption or MAC. The
  CRC-32 detects corruption, it does not authenticate.
* No MTU discovery; the caller picks `fragment_bytes` and gets
  `FragmentTooLargeForWindow` if the pacer's window is too small.

## Missing hardware evidence

* 3 kbps PTT voice **intelligibility is not testable here.** This host has no
  audio hardware and no codec in the loop; the `voice-minimal` row is a
  bandwidth figure, not a listening test. The roadmap acceptance sentence
  ("a 3 kbps continuous link carries intelligible PTT voice") is unverified.
* No LoRa and no BLE hardware has run this crate. There is no
  hardware-in-the-loop result for either path, no measured airtime, no measured
  frame loss on a real channel and no MTU measurement. The emulator's loss,
  jitter and duty values are configuration, not measurements.
* No test was added or run, per the task constraints. The transcript above is a
  single example binary; the crate checks it compiles with `cargo check` and
  `cargo fmt --check` only.
