# Protocol and format versions

Every wire protocol, on-disk format and compatibility contract carries an
explicit version. At **v1.0.0 these values are pinned**: the numbers below are
the v1.0.0 contract. They are not reset at the release; they are frozen and
incremented from here.

`scripts/check-version-pins.sh` parses the machine-readable block at the bottom
of this file and verifies each value against the constant in the source tree. A
mismatch fails the check. The gate runs it before tagging.

## Rules

- **Pinned at v1.0.0, release-aligned.** The **public** protocol strings are
  set by the release: at v1.0.0 the guild protocol becomes `/ovvc/1.0.0` and
  the invite version is the release-aligned string `1.0.0`. Numeric counters
  (IPC counter, shard format, event version) keep their own sequence and are
  documented beside the release-aligned strings.
- **Increment by change, not by release.** A release that changes no wire,
  format or compatibility contract leaves every number alone, however large the
  version bump.
- **Breaking change** → bump the major component (or the numeric version by one
  where the type is a plain `u8`/`u16` counter) and state the incompatibility in
  `CHANGELOG.md` and the relevant protocol doc.
- **Additive change** → bump the minor component where the type has one
  (`IPC_PROTOCOL` is `major.minor`); otherwise bump the counter and keep the
  decoder accepting the old shape.
- **No silent change.** A PR that alters a shape but not its version is a bug,
  and the check script cannot catch it: review must.
- **Deprecation window.** An old shape is decoded for at least one minor release
  after the replacement ships, unless it is a security fix, which may be removed
  immediately and must be named in `CHANGELOG.md`.

## The pinned set

| Constant | Meaning | Consumer | Repo |
| --- | --- | --- | --- |
| `PROTOCOL` | guild request-response protocol (`/ovvc/6`; `/ovvc/5` is refused at the handshake, `PROTOCOL_LEGACY`) | `ovvc-net` | `ovvc-utils` |
| `KAD_PROTOCOL` | DHT protocol id | `ovvc-net` | `ovvc-utils` |
| `IDENTIFY_PROTOCOL` | Identify protocol id | `ovvc-net` | `ovvc-utils` |
| `ANNOUNCE_VERSION` | peer announcement format | `ovvc-net` | `ovvc-utils` |
| `IPC_PROTOCOL` | daemon/client major.minor | `ovvc-ipc` | `ovvc-utils` |
| `IPC_VERSION` | monotonic IPC op counter | `ovvc-ipc` | `ovvc-utils` |
| `CONTROL_VERSION` | control frame version | `ovvc-control` | `ovvc-utils` |
| `EVENT_VERSION` | signed event body version | `ovvc-core` | `ovvc-utils` |
| `INVITE_VERSION` | invite code version (release-aligned string; legacy u8 1–3 still decode) | `ovvc-core` | `ovvc-utils` |
| `POLICY_VERSION` | guild policy schema | `ovvc-core` | `ovvc-utils` |
| `CONFIG_VERSION` | layered config schema | `ovvc-config` | `ovvc-utils` |
| `SHARD_FORMAT_VERSION` | redb shard layout | `ovvc-store` | `ovvc-utils` |
| `DATA_FORMAT_VERSION` | data-directory layout and migration gate | `ovvc-core` | `ovvc-utils` |
| `MEDIA_VERSION` | media packet version | `ovvc-media` | `ovvc-utils` |
| `VIDEO_FRAGMENT_VERSION` | video fragment version | `ovvc-media` | `ovvc-utils` |
| `COURIER_VERSION` | courier bundle version | `ovvc-media` | `ovvc-utils` |
| `MEDIA_KEY_VERSION` | media key schedule version | `ovvc-crypto` | `ovvc-utils` |
| `SIGNATURE_ENVELOPE_VERSION` | hybrid signature envelope | `ovvc-core` (re-exported by `ovvc-crypto`) | `ovvc-utils` |
| `BUNDLE_FORMAT` | server bundle manifest and founder-signed head | `ovvc-server` | `ovvc-server` |
| `ABI_VERSION` | plugin manifest ABI | `ovvc-plugin` | `ovvc` |
| `SDK_VERSION` | client SDK crate version | `ovvc-sdk` | `ovvc-sdk` |

`SDK_VERSION` pins the Rust SDK crate. The wire contract it speaks is
`IPC_PROTOCOL`; the crate version moves independently of the wire.

The low-bandwidth profile added `WireResponse::Compressed` at guild protocol
`/ovvc/5`. Version 6 adds `WireRequest::ControlRelay`, so a member that is not
directly connected to the author can still receive a signed broadcast control
frame. The current protocol is `/ovvc/6`; `/ovvc/5` is refused at the
handshake. Neither change touches the signed event body, so `EVENT_VERSION` and
`SIGNATURE_ENVELOPE_VERSION` stay put. `IPC_PROTOCOL` 11.7 appends
`Op::SetLowBandwidth`; the daemon-only `low-bandwidth` capability keeps an
older daemon from ever receiving it.

Custom emoji and stickers are additive event kinds (tags 46 and 47) behind the
existing version-2 tag envelope, so `EVENT_VERSION` stays at 2. The 0.5 line
sets `IPC_PROTOCOL` to the build's `major.minor` (0.5 here, with `IPC_VERSION`
6), appends `Op::DeleteGuild`, `Op::EmojiList`, `Op::SetOutputVolume`,
`Op::SetUserVolume` (the volume ops behind the existing `voice-audio`
capability), `Op::GetVoiceInput` and `Op::SetVoiceInput` (behind the new
`voice-input` capability), `Op::GetVideoStatus` (behind the existing
`video-options` capability) and `Op::SetPushToMuteHeld` (behind `voice-input`).
The new `screen-audio` capability is advertised only where the monitor path
exists. Every 11.x peer is fenced at the handshake.

Hybrid event signatures did **not** move `EVENT_VERSION` or
`SIGNATURE_ENVELOPE_VERSION`. The signature is outside the signed body, so the
body encoding and its version are unchanged; the new shape is carried inside
the existing `Vec<u8>` signature field and adds the
`ml-dsa-65-verifying-key` scheme id to the already-versioned envelope, which
stays version `1`. A reader accepts both the 64-byte legacy shape and the
hybrid envelope; requiring hybrid-only is a later switch and will be recorded
in `CHANGELOG.md`.

## Machine-readable pins

```pins
PROTOCOL=/ovvc/6 ovvc-utils
KAD_PROTOCOL=/ovvc/kad/1 ovvc-utils
IDENTIFY_PROTOCOL=/ovvc/identify/1 ovvc-utils
ANNOUNCE_VERSION=1 ovvc-utils
IPC_PROTOCOL=0.5 ovvc-utils
IPC_VERSION=6 ovvc-utils
CONTROL_VERSION=11 ovvc-utils
EVENT_VERSION=2 ovvc-utils
INVITE_VERSION=1.0.0 ovvc-utils
POLICY_VERSION=2 ovvc-utils
CONFIG_VERSION=2 ovvc-utils
SHARD_FORMAT_VERSION=1 ovvc-utils
DATA_FORMAT_VERSION=1 ovvc-utils
MEDIA_VERSION=1 ovvc-utils
VIDEO_FRAGMENT_VERSION=1 ovvc-utils
COURIER_VERSION=1 ovvc-utils
MEDIA_KEY_VERSION=2 ovvc-utils
SIGNATURE_ENVELOPE_VERSION=1 ovvc-utils
BUNDLE_FORMAT=2 ovvc-server
ABI_VERSION=1 ovvc
SDK_VERSION=0.5.0-alpha.1 ovvc-sdk
```
