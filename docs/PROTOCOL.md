# Protocol

ovvc has four protocol surfaces:

1. **The signed event log**, which is durable, replicated and verified by every
   member.
2. **The peer sync protocol**, which moves events between libp2p nodes.
3. **The control plane**, which carries ephemeral signed frames such as
   presence, typing and call signalling.
4. **The local IPC protocol**, which connects a frontend to its daemon.

Each surface has its own version number and its own compatibility rule. A
shape change that an old peer cannot decode bumps a major version and is
refused at the boundary instead of being misread.

## Version summary

| Surface | Current version | Constant |
| --- | --- | --- |
| Event log | 2, with version 1 readable forever | `EVENT_VERSION` |
| Invite | `1.0.0` (release-aligned string), with u8 versions 1–3 decodable | `INVITE_VERSION` |
| Guild sync protocol | `/ovvc/5`, with `/ovvc/4` refused at the handshake | `PROTOCOL` |
| Control plane | 11 | `CONTROL_VERSION` |
| Local IPC | 0.5, flat counter 5 | `IPC_PROTOCOL`, `IPC_VERSION` |
| Guild policy | 2 | `POLICY_VERSION` |
| Configuration file | 2 | `CONFIG_VERSION` |
| Media packet | 1 | `MEDIA_VERSION` |
| Media key schedule | 2 | `MEDIA_KEY_VERSION` |

The full pinned set of 19 values, including the plugin manifest ABI, is in
[VERSIONS.md](VERSIONS.md) and is checked mechanically by
`scripts/check-version-pins.sh`.

## 1. Signed event log

An event is the durable unit of state. Every event has the same envelope,
whatever its kind, and the envelope is what a signature covers.

```text
EventBody {
  version: u8,
  guild_id: GuildId,
  channel_id: Option<ChannelId>,
  author: AuthorId,
  seq: u64,
  lamport: u64,
  timestamp: u64,
  prev: Option<EventId>,
  kind: EventKind,
}

SignedEvent {
  body: EventBody,
  signature: Vec<u8>,  // 64-byte Ed25519, or a hybrid envelope
}
```

* **Identity.** The author id is an Ed25519 public key. The signature domain for
  a legacy event is `ovvc/event/v1\0`, so a signature from another ovvc surface
  cannot be replayed as an event. An identity file is still the raw 32-byte
  Ed25519 seed; the ML-DSA-65 key is derived from the same seed with a BLAKE3
  domain separator, so an existing file gains post-quantum signing without a
  format change and the author id is unchanged.
* **Event signatures are hybrid, with a dual read.** A new write signs with the
  hybrid envelope (`ovvc/event/v1-hybrid\0`): three parts, in this order,
  `ed25519`, `ml-dsa-65`, `ml-dsa-65-verifying-key`. The Ed25519 and ML-DSA-65
  parts both cover the canonical body **and** the carried ML-DSA-65 verifying
  key, so the key cannot be swapped without breaking Ed25519. The envelope is
  5336 bytes for the three parts (the two signature parts alone are 3381).
  A record whose `signature` is exactly 64 bytes is a legacy event and verifies
  Ed25519-only against `ovvc/event/v1\0`. Any other accepted shape must be the
  exact three-part envelope, decode canonically, carry every part and verify
  every part; a missing, duplicated, unknown or invalid part is refused. A
  blob over 8 KiB is refused as `event signature is too large` before it is
  decoded. This is the dual-read window: new binaries read old and new records;
  a release that requires hybrid-only is a later switch.
* **No event version bump.** The signature is outside the signed body, and the
  body encoding did not change, so `EVENT_VERSION` stays 2. The hybrid signing
  domain is separate from the frozen legacy domain; an old record keeps its
  bytes and its signature. A peer that predates hybrid signatures cannot decode
  the new records, so the change is forward-incompatible for that binary, but
  it is carried entirely in the existing `Vec<u8>` signature field: no new
  envelope field, no new event kind, and no wire-protocol version to bump.
* **Canonical encoding.** A value is postcard encoded and then re-encoded
  after decoding. If the two byte strings differ, the value is rejected. This
  closes the gap where trailing bytes or overlong varints let one logical value
  have several wire spellings.
* **Event versions.** Version 1 encodes `EventKind` as a positional enum, so an
  unknown kind makes the body undecodable. Version 2 encodes a `(tag, payload)`
  pair, so an unknown tag is preserved and ignored. A reader accepts versions 1
  and 2.
* **Event kinds.** `GuildCreated`, `ChannelCreated`, `CategoryCreated`,
  `MemberJoined`, `MemberJoinedV2` (the proof-backed admission join),
  `MemberRenamed`, `MemberLeft`, `Message` and its later versions,
  `MessageEdited`, `MessageDeleted`, `ReactionAdded`,
  `ReactionRemoved`, `ReadUpTo`, `MemberProfileUpdated`, `DirectMessageOpened`,
  the moderation kinds `MemberKicked`, `MemberBanned`, `MemberTimedOut` and
  `MessagePurged`, and an `Unknown` carrier for a newer tag.
* **Causality.** `seq` is the author's sequence number and `prev` is the
  previous event id from that author. `lamport` is the guild-wide logical
  clock, advanced on import to at least the highest value seen plus one.
  `checked_add` is used at the top of the range, so a guild fails cleanly
  instead of wrapping.
* **Validation.** The store checks the supported version, the guild and channel
  relationship, the per-kind structural rules, the Lamport range, the `seq`/`prev`
  shape and head linkage, the timestamp inside a 24-hour future-skew window, and
  the size caps before indexing. The first imported event in a guild must be
  its creation event with a bounded clock, so a peer cannot park the clock at
  `u64::MAX` on an empty store. An `EventKind::Unknown` payload is capped at
  the 16 KiB message-body limit, and one author may contribute at most 200,000
  events to a commune, after which imports fail with the stable
  `author log budget exhausted` error.
* **`seq`/`prev` and the author head.** On import an event must have the right
  pair shape (`seq == 0` carries no `prev`; every later event carries one) and
  its `prev` must be the author's current head in `AUTHOR_STATE`. A mismatch is
  refused as a fork and recorded as a one-row `PrevConflict`
  (`expected`, `previous`, `count`), so two histories are visible instead of
  the first arrival silently winning. A replayed event that is already stored
  is reported as a duplicate before the head check, so recovery and retry stay
  idempotent. Local writes build `seq`/`prev` from the same state and apply the
  per-kind field rules at the call sites, but `append_new_event` does not run
  `validate_import`; a local write is trusted because the caller holds the
  identity, not because it passed the roster gate.
* **Roster admission is enforced.** The store keeps `MEMBER_HISTORY` and
  answers `author_was_member_at(guild, author, (lamport, event_id))`, and a
  founder can write a `RosterAdopted` marker (reserved tag 20 `Unknown`). When
  the marker exists, or when a `MemberJoinedV2` has been applied,
  `validate_import` refuses any non-membership event whose author was not on the
  roster strictly before the event's `(lamport, event_id)` position
  (`343e123`). `MemberJoined`, `MemberJoinedV2` and `RosterAdopted` are the
  exception, because the join is what admits the author; the founder is exempt
  because guild creation predates its own join. A guild with no marker is legacy:
  it imports and serves as before and logs one warning, and `Store::adopt_roster`
  freezes the current roster. The warning names `ovvc guild adopt-roster <guild>`,
  which exists as IPC op `AdoptRoster`; after it runs,
  admission is enforced for that guild.
* **Log recovery.** Each record carries a trailing CRC32C. A torn tail is
  truncated to the last good record; an interior checksum failure is a hard
  `corrupt event log` error instead of a silent skip. A durable recovery cursor
  lets a reopen index only the missing suffix (2.0 ms versus 454-596 ms for a
  full 4006-event replay in the proof run).
* **Edits and deletes.** An edit or delete names its target event and must
  match the target author and channel. A delete is a tombstone, not a rewrite
  of history.
* **Moderation effects.** A kick tombstones the target's roster row; a ban does
  the same and records a `BANS` row that refuses later joins and content until
  its absolute `until` (or forever when `until` is `None`); a timeout leaves the
  roster alone and refuses only new content until its deadline, so reading
  still works; a purge folds the named message to a visible tombstone and hides
  it from search. These refusals are peer-local and wall-clock based (a ban or
  timeout is advisory on a partitioned peer), and an expired row stops applying
  without a second event.
* **Message caps.** A message body is at most 16 KiB, a name is at most 100
  bytes, and a message may mention at most 50 members. A display name or body
  that contains control characters or bidi overrides is rejected.
* **Attachments.** An attachment is announced as a BLAKE3 hash, a size, a
  media type and a display name. At most 10 attachments are allowed per
  message, each at most 25 MiB, with a name of at most 200 bytes and a media
  type of at most 100 bytes. The blob itself is content addressed and fetched
  separately.
* **Profiles.** About text is at most 2000 bytes, pronouns at most 64 bytes,
  and a profile has at most 5 links of at most 512 bytes each.
* **Local index sharding.** The store is a set of redb indexes over the
  canonical per-guild event logs. `index.redb` is the meta shard (`GUILDS`,
  `EVENTS_BY_ID`, guild metadata claims); `shards/<guild_hex>.redb` holds each
  commune's channels, members, event indexes, clocks and read state; and
  `blobs/<nn>.redb` holds attachment bytes in 16 buckets. `EVENTS_BY_ID` stores
  a 48-byte `EventRef` (32-byte guild id plus 16-byte `EventLocation`). A
  deleted guild shard is rebuilt from its log, and a legacy `index.redb`
  migration copies `BLOBS` into the blob shards so attachments survive;
  `index.legacy.redb` is kept until an operator verifies the copy.
  `EVENTS_BY_ID` is still one global table, the bucket count is fixed at 16, and
  the store has no erasure-coded storage (the standalone `ovvc-erasure` crate is
  not wired in).
* **Invites.** An invite is a signed `InviteBody` with a guild id, guild name,
  host author id, dial addresses, creation time, optional expiry and the
  **founder** author id it pins. The current shape (`INVITE_VERSION = "1.0.0"`)
  carries the release-aligned version as a **string**: every version 3 field
  plus `invite_id` (16 random bytes), `single_use` and an optional `invitee`.
  The signing domain is `ovvc/invite/release\0`, which no legacy body uses, so
  a signature over a u8-version body cannot authorise an otherwise identical
  string-version body. The signed body covers the version string, the founder,
  the id and the admission options, so none of them can be edited after
  minting. Minting (`Invite::new_with_founder`, `new_with_admission`) and
  verification both require `host == founder`, so a member cannot mint a code
  that looks authoritative for a commune they do not own; the pin also stops a
  stranger who knows the guild id from claiming a fresh `GuildCreated` before
  the real history arrives. An unpinned connect for an existing guild reads the
  pin from the stored guild, so resume and repair keep the same founder. The
  encoded form is limited to 8192 characters.
* **Admission proof.** A version 3 join carries an `AdmissionProof` in its
  `MemberJoinedV2` event and optionally in `Hello`. The proof binds the guild,
  the author, the invite and the local clock; the store refuses a proof that
  names a founder other than the guild's, and refuses a single-use `invite_id`
  when it has already admitted a **different** author. Replaying the exact same
  event is idempotent; a multi-use code stays redeemable by any bearer, and an
  `invitee` is checked when the code names one. A version 2 proof is rejected on
  sight because it carries no `invite_id`.
* **Legacy u8 invites.** The u8 versions 1, 2 and 3 still decode and verify
  under their original domains. A v1 body has no `founder` field, so
  `Invite::decode` reads it under `ovvc/invite/v1\0` and normalises
  `founder = host`: the host is the only authority the code names, so it is the
  safest available pin. A v1 body cannot carry a delegated admin, and `verify`
  rejects a body whose `founder` differs from `host` for every version. A v2
  body keeps its `ovvc/invite/v2\0` domain and decodes with an all-zero
  `invite_id`, `single_use = false` and no `invitee`. A v3 body keeps
  `ovvc/invite/v3\0` and all admission fields; it is still admitted exactly
  like a release-aligned code. A decoded legacy code reports
  `is_release_aligned() == false` and re-encodes byte-for-byte in its old u8
  shape, never as a string-version body.
* **Delegated admin invites** are not modelled yet and need roster roles plus
  the v3-signed founder pin.

## 2. Peer sync and forwarding

`ovvc-net` uses libp2p. The transport is TCP with Noise and Yamux, and the
request-response behaviour carries the sync exchange on protocol `/ovvc/5`
(`PROTOCOL`). Kademlia uses `/ovvc/kad/1` and identify uses `/ovvc/identify/1`.
A peer that speaks only `/ovvc/4` (`PROTOCOL_LEGACY`) is refused, and the
diagnostic names both versions so an operator knows to upgrade both ends.

Version 5 adds one optional response variant, `Compressed { algorithm,
original_len, payload }`. It is a transport wrapper: `payload` is the DEFLATE
(Zlib) encoding of the postcard bytes of an inner `WireResponse`, which the
receiver decompresses and decodes before handling. It is used only by a peer
that enabled the low-bandwidth profile and only when the inner frame is above
the threshold and actually shrinks. The signed event bodies inside are
untouched and verify exactly as before. A corrupt frame is refused with a
diagnostic, and a nested wrapper is refused. Because the wrapper is a new
variant, an older peer would misdecode it, so the major version moves and an
`/ovvc/4` peer is refused at negotiation instead.

The opt-in profile that uses this variant — its measured byte table, media caps
and coalescing rules — is [LOW-BANDWIDTH.md](LOW-BANDWIDTH.md). Low-bandwidth
keeps the default hybrid Ed25519 + ML-DSA-65 event signatures. The
`signatures = "ed25519"` downgrade still present in this tree is withdrawn in
the next change and is not a supported profile option.

The libp2p peer id is derived from the same Ed25519 key as the author id, so a
dial can be pinned to the expected author and a relay cannot substitute a
different key at the transport layer.

**Wire shape.** `Sync { guild_id, cursor, limit }` remains the guild walk.
`ChannelSync { guild_id, channel_id, cursor, limit }` asks for one channel's
range. Both answer with `Events { events, more, next }`, where `next` is the
cursor after the last event the responder examined (including events it
filtered out) so a page that carried no visible event still advances the
caller. The cursor is `(lamport, event_id)`, an exclusive lower bound, and it
is scoped to the request: a channel cursor names an event in that channel, and
replaying it against another channel is refused. A page whose boundary falls
inside a Lamport tie group resumes at the next event id instead of skipping the
rest of the tie.

`Sync` always returns the guild skeleton (channels, categories, members, roles
and their overrides). A content event is included only when the requesting
author holds `VIEW_CHANNEL` on its channel, so guild-wide sync cannot be used
to read a hidden channel. `ChannelSync` is the explicit channel-scoped form and
requires the same bit; a member without it gets a stable
`permission denied: view channel` refusal, not an empty page. A founder answers
`u64::MAX` and sees every channel. Threads are separate channel ids in v1: a
parent-channel sync does not implicitly include its threads, because a thread
inherits overrides and can have its own visibility; the caller asks for the
thread's id under the same gate when it may see it.

Imported events are verified and validated before they are stored. After a
successful import, the daemon forwards the event to the other connected
members of the same commune, with retry and backoff, so a line topology
converges without a direct link between every pair. Forwarding is
channel-scoped too: a peer whose author lacks `VIEW_CHANNEL` on the event's
channel is skipped, and the receiving node refuses a delivered content event
whose author or local identity cannot view its channel. A failed or timed-out
sync clears its marker and retries with exponential backoff, and a periodic
low-priority resync fills any gap left by a missed forward.

**Membership gate.** `Sync`, `ChannelSync`, `Deliver`, `Control`, `Blob` and
`Media` require the connection's author to be on the guild roster, or the
connection to have presented a valid `Hello` admission proof (`343e123`). The
peer id pins the author key, so the gate cannot be satisfied by naming someone
else. A guild with no roster marker is legacy: it is allowed through after a
one-time warning, so an upgrade does not lock the commune out before its
founder adopts a roster. A request that fails the gate is answered with a
stable `membership required` error.

**Channel gate.** On the channel-scoped path `VIEW_CHANNEL` is a real gate:
`ChannelSync`, `Deliver` of a content event, and `Blob` for an attachment that
is only reachable from a hidden channel are refused. Attachments are
content-addressed and carry no channel on the wire, so the responder derives
the scope from the messages or profile that name the hash. It serves the blob
when at least one referencing channel is visible to the requester (or the
reference is a guild-level profile avatar), and refuses with the stable
`attachment is not visible in any channel this author can view` otherwise.
This is a conservative scan in v1; an attachment index is the recorded
follow-up.

**Inbound request budget.** `Sync`, `Deliver`, `Blob` and `Media` pass through
one per-peer token bucket (burst 32, refill 16/s), a process-wide bucket (burst
512, refill 800/s) and a per-remote-IP bucket (burst 128, refill 64/s), because
peer ids are free. At most 4 requests are in flight per peer and 16 globally. A
request that cannot get a slot waits in one bounded global queue (64 entries,
at most 8 per peer) and is dropped once it is 30 s old. An in-flight slot is
released as soon as the store work finishes, before the response is queued; the
drain skips a peer that cannot be admitted and tries the next entry, so one
saturated peer does not block the queue. A 25 MiB blob is charged to the
governor and read from the store once per transfer (a 2-entry cache serves the
chunks); a true store range API is the recorded follow-up. A forwarded
`Deliver` is capped at 8 in flight per peer, and a sync page is not forwarded
event by event: the receiver's periodic resync covers the other peers.

`Media` additionally requires the sender to have proved this guild and the
packet's claimed author to be the key the peer id pins. A mismatch is dropped
and logged at most once per peer per 60 s; it never becomes a frontend
diagnostic storm.

Address hygiene is source-aware, not a cosmetic detail. A configured `dial` or
relay target is user/founder-authorised and may be any class, including
loopback and DNS. A peer-discovered address goes through `address_allowed`:

* the address must be a structurally usable IP literal or DNS name plus TCP
  (this transport does not dial QUIC or WebSocket; a wildcard, multicast,
  reserved or link-local address is rejected by the usability check);
* a DNS name from an untrusted source is refused outright, because it can
  resolve anywhere and can change between the check and the dial;
* an own-host target (loopback, `0.0.0.0`/`::`, `localhost`) from an untrusted
  source is refused unless `OVVC_NET_ALLOW_LOCAL` is set, so a remote peer
  cannot make this node dial a service on its own host;
* RFC1918 and IPv6 ULA (`fc00::/7`) peers are allowed, because they are
  ordinary guild peers on a LAN.

Link-local (`169.254/16`, `fe80::/10`) is still filtered by the multiaddr
usability check even though the class policy would allow it: a multiaddr cannot
carry the interface scope a link-local dial needs. The node's own listen and
external addresses are removed, duplicates are dropped, and the announce list
is ranked and capped. Every dial uses the expected peer id and a
disconnected-and-not-dialling condition. The libp2p DNS transport is enabled
(`324fc59`) so a configured hostname can be dialled; untrusted names never
reach it. Before that commit the swarm had a comment claiming DNS was enabled
while it was not.

A listening socket is not proof of reachability. A host firewall can drop the
inbound TCP dial after the daemon binds, so `ovvc firewall check`, the
`ovvc doctor` line and the daemon's one-time startup warning report the host
verdict and the exact allow command. The program never opens a firewall itself;
see [FIREWALLS.md](FIREWALLS.md).

## 3. Control plane

The control plane is `ovvc-c`. Every frame is signed, versioned, bounded,
timestamped and nonce-tagged. The signing domain is `ovvc/control/v1\0`.

```text
ControlFrame {
  version: u16,
  kind: ControlKind,
  session: SessionId,
  author: AuthorId,
  timestamp_ms: u64,
  nonce: u64,
  body: ...
  signature: [u8; 64],
}
```

* **Sessions.** `SessionId::for_guild` derives the guild-wide session for
  presence and typing. `SessionId::for_voice_channel` hashes the guild and
  channel ids, so every member computes the same call session with no round
  trip and two channels never share a replay namespace.
* **Session admission and cap.** A remote frame is refused before it reaches
  the hub unless its session id is the guild-wide id, a voice-channel id the
  daemon can verify, or an existing known voice session. A peer-chosen id is
  logged as a security event and dropped instead of creating an empty session
  that membership would then refuse forever. The hub keeps at most
  `MAX_SESSIONS = 4096`; when full it evicts the oldest idle session first and
  only then the least recently touched one. The control tick's `expire` drops
  idle sessions too.
* **Replay and rate limits.** A frame outside a 5-minute clock-skew window is
  refused. A per-session replay guard holds at most 256 nonces and tracks at
  most 4096 sessions. A rate limiter bounds how often a peer may send.
* **Bounded frames.** A control frame is at most 64 KiB. An SDP body is at
  most 48 KiB, an ICE candidate at most 2 KiB, and a media stream id at most
  64 bytes. A display name in a roster entry is at most 100 bytes.
* **Kinds.** `Join`, `Leave`, `Claim`, `Heartbeat`, `State`, `Roster`,
  `Presence`, `Typing`, `Ping`, `Pong`, `VoiceJoin`, `VoiceLeave`,
  `VoiceState`, `VoiceHeartbeat`, `VoiceQuality`, `RtcOffer`, `RtcAnswer`,
  `RtcCandidate`, `RtcBye`, `VoiceKey`, `VoiceKeyCiphertext`, `VoiceKeyConfirm`
  and `VoiceSyncRequest`.
* **Quality reports.** `VoiceQuality` carries a window in milliseconds and a
  bounded list of per-sender loss samples, each naming a sender with
  `loss_permille`, `received` and `expected`. The receiver computes them from
  a clock-free sequence window, so a deafened receiver sends nothing and a
  mute or idle sender cannot force a downgrade. The daemon validates the
  window bounds, the report count, `loss_permille <= 1000`, `received <=
  expected` and a unique non-zero sender, then routes the reports to the audio
  engine or the hub mixer.
* **Source profile.** `VoiceHeartbeat` carries the profile the sender is
  currently encoding, so a late joiner can show the call's live tier before it
  has decoded a packet. The daemon fills it from its audio map and falls back
  to the standard tier when the call has no audio service.
* **Voice keys.** `VoiceKey` carries a member's 1216-byte X-Wing encapsulation
  key for a key epoch. The X-Wing key is X25519 plus ML-KEM-768, so the
  classical and post-quantum halves must both be broken to recover the
  agreement. The frame signature binds the key to the sender's author id, and
  the receiver installs the key only after verifying that signature.
  `VoiceKeyCiphertext` carries the 1120-byte encapsulation addressed to one
  peer, and `VoiceKeyConfirm` carries that peer's 32-byte confirmation tag.
  Media is refused in both directions until the tag verifies, so a
  classical-only or downgraded peer cannot fall back to an unconfirmed key.
* **RTC signalling.** SDP offers, answers and ICE candidates travel in signed
  control frames. The daemon verifies and routes them and keeps no media state
  in the control session.
* **Late join.** `VoiceSyncRequest` asks the existing call members to
  re-announce their membership and current epoch key, which is the recovery
  path for a member that joins a commune after a call is already live.
* **Election.** A `Priority` claim carries trust tier, reachability, RTT,
  upload and download capacity, battery, uptime, CPU load, memory use, recent
  transport failures, cores, hardware encode and decode, active calls, hub
  cooldown, worst RTT, loss, unreachable members and the number of members
  measured. A candidate below an eligibility floor, or one that reports an
  unreachable member, is not ranked. The ranking is deterministic and falls
  back to the lower author id. The master holds a lease, a backup stands by,
  and promotion requires positive liveness after the old lease plus grace.

## 4. Local IPC

The local protocol connects a frontend to its daemon over a Unix domain
socket. The daemon checks the peer's OS uid before accepting a connection, so
another user on the same host cannot attach.

* **Handshake.** The client sends `Hello` with a client name, protocol string
  and capability list. The daemon answers `Welcome` with its version, protocol,
  maximum frame size and capability list, or `Rejected` with a reason. The
  handshake is read with a 64 KiB cap, and a major protocol mismatch is
  refused.
* **Framing.** Frames are length-prefixed postcard with an explicit maximum.
  After the handshake the limit is `MAX_ATTACHMENT_BYTES` plus 1 MiB, because
  `PutBlob` carries a whole attachment in one frame, so neither end needs a
  chunked upload protocol.
* **Compatibility.** The 0.5 line sets `IPC_PROTOCOL` to the build's
  `major.minor`, so this tree is 0.5 with a flat `IPC_VERSION` counter of 5.
  Compatibility is decided on the major number alone, so matching majors keep
  talking when only additive frames changed. A postcard-incompatible shape
  change bumps the major number. The reset fences every 11.x peer at the
  handshake: a 0.5 daemon and an 11.x frontend refuse each other instead of
  misreading an appended discriminant. The historical sequence still explains
  the shape: version 10.0 added the adaptive voice-profile fields to
  `VoiceAudioStats`; version 11.0 added `media_key_schedule` and
  `key_confirmed`, a postcard shape change that a 10.x frontend cannot decode;
  version 11.1 added `DaemonEvent::Resync { skipped }` (`91a5575`), an additive
  frame; 11.4 appended `Op::CreateThread`, `Op::ListThreads` and
  `Reply::Threads`; 11.5 appended `Op::RoleWrite`; 11.6 appended
  `Op::Moderation` and `Op::ModerationState`; and 11.7 appended
  `Op::SetLowBandwidth`. The 0.5 surface folds in everything appended after
  that: `Op::EmojiWrite`, `Op::EmojiList`, `Op::GetVideoOptions`,
  `Op::SetVideoOptions`, `Op::ListFriends`, `Op::GetSocialSettings`,
  `Op::SetSocialSettings`, `Op::SendFriendRequest`,
  `Op::RespondFriendRequest`, `Op::BlockPeer`, `Op::UnblockPeer`,
  `Op::DeleteGuild`, `Op::SetOutputVolume`, `Op::SetUserVolume`,
  `Op::SetMicTest`, `Op::GetVoiceInput`, `Op::SetVoiceInput`,
  `Op::GetVideoStatus` and `Op::SetPushToMuteHeld`, each behind its own
  capability and each appended so no earlier discriminant moves.
* **Capabilities.** The registry is closed and both ends only advertise known
  names. The daemon advertises `voice`, `voice-audio`, `video`, `control`,
  `presence`, `typing`, `dm`, `dm-call`, `attachments`, `notifications`,
  `policy`, `capabilities`, `audio-devices`, `pq-hybrid`, `events-after`,
  `channel-events-after`, `read-cursor`, `permissions`, `threads`,
  `role-write`, `moderation`, `low-bandwidth`, `emoji`, `video-options`,
  `social`, `commune-delete`, `voice-input` and `screen-audio`. A frontend also
  advertises `theme`. An unknown client capability is rejected so a new client
  cannot assume an old daemon understands it. `low-bandwidth` gates
  `Op::SetLowBandwidth` (appended at IPC 11.7 and still advertised on the 0.5
  surface): it toggles transport coalescing/compression and media caps, never
  event signatures.
* **Runtime report.** `Op::Capabilities` returns what this build actually
  compiled and selected: audio backends, the selected backend, implemented
  codecs, media transports, feature flags and whether video is descriptor only.
  This is the honest answer a frontend uses instead of guessing from its own
  feature flags.
* **Events.** The daemon fans events out to attached frontends over a bounded
  broadcast channel (`EVENT_CHANNEL_CAPACITY = 512`). A frontend that falls
  behind is not dropped silently: the daemon's per-connection forwarder sees
  `Lagged(skipped)`, writes `DaemonEvent::Resync { skipped }`, and the frontend
  reloads history and control state from storage instead of trusting the
  incremental events it did get (`91a5575`, `245e550`). `ovvc-remote` maps a
  lag it detects itself to `ClientEvent::Resync { skipped }`, so the GUI and TUI
  both react to the gap.
* **Concurrency and timeouts.** Each attached connection runs at most
  `REQUEST_CONCURRENCY = 8` requests at once; further requests wait their turn,
  so one frontend cannot flood the daemon. A frontend call defaults to a 30 s
  deadline (stopping the daemon makes `daemon_status()` fail with `daemon
  request timed out after 30s`); `GetBlob` and `FetchBlob` get 120 s. A refused
  or dropped daemon surfaces as a classified error, not an indefinite hang.
* **Socket and platform.** The socket is bound to a temporary path, chmod
  `0600`, then renamed into place, so another user cannot connect between bind
  and chmod. The uid check is compiled on Linux and Android. On any other
  Unix, `bind_socket` refuses to start rather than serve a socket it cannot
  authenticate, because the kernel peer-credential call is not implemented
  there.

## Compatibility rules

* A durable event version is accepted only when the receiver implements it.
  Version 1 stays readable forever. A new event version is a deliberate
  migration, not an implicit bump.
* A control frame carries a version and is refused when it does not match.
  Because the frame is postcard decoded before the version field is checked, an
  incompatible shape can fail at decode or at the version check, so both
  outcomes must be treated as a refusal.
* An IPC handshake compares the major protocol number. A major mismatch is
  refused before any request is parsed.
* An invite is the release-aligned string `1.0.0`. Legacy u8 versions 1, 2 and
  3 stay decodable and verifiable under their own signing domains: v1
  normalises `founder` to the signed host, v2 keeps its own domain and decodes
  with an all-zero `invite_id`, and v3 keeps its admission fields. A proof for
  a pre-v3 body is refused. A body with `host != founder` is refused at verify
  for every version.
* A configuration file is migrated from version 1 to version 2 before
  deserialisation. A missing additive table takes its default and does not
  force a rewrite.
* Adding a variant at the end of an enum is additive for postcard only when
  the existing indices do not move. A whole-struct shape change is not
  additive and bumps the major version.
