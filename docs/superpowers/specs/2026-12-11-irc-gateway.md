# IRC gateway (`ovvc-irc`) — design note

Date: 2026-12-11
Phase: 7.5

## What this is

`ovvc-irc` is an opt-in frontend that lets an IRCv3 client talk to one or more
ovvc guilds through the local daemon. It is a gateway, not a second protocol
server:

```text
IRCv3 client --TCP--> ovvc-irc --ovvc-remote/IPC--> ovvc-daemon --> store/peers
```

Every line accepted by the gateway becomes an ordinary event signed by the
daemon's attached author. Every line it emits is derived from events the daemon
already holds. The crate never opens redb, never links `ovvc-net`, never owns an
identity, and never writes a new event kind.

## Layers

| Module | Responsibility |
| --- | --- |
| `codec` | Parse/serialise one IRC line: tags, prefix, command, params, trailing. Malformed input returns `ParseError`; no panics. |
| `gateway` | Resolve the configured guilds/channels into the exposed IRC surface and load the token file. |
| `session` | Per-connection state machine. The only place that turns IRC commands into `RemoteClient` calls. |
| `server` | Loopback TCP listener and per-connection tasks. |
| `config` | `irc.toml`, loopback-by-default, non-loopback refusal. |
| `rate` | Per-session and per-token fixed-window limits plus the concurrent-session cap. |

## Mapping

| IRC | ovvc |
| --- | --- |
| Network | Guilds are exposed as one logical network; `#channel` is namespaced per guild when two guilds share a channel name. `#guild-short/channel` is accepted as an unambiguous alias. |
| `#channel` | A textual `ChannelMeta` (`ChannelKind::Text` / `Announcement`), lowercased into `#...`. Voice and forum channels are never exposed. |
| Nick | Guild roster display name, sanitised to the IRC nick grammar. A collision inside one guild appends the author's short hex id. A connection's own nick uses its registered nick so its echo and NAMES entry agree. |
| `JOIN` / `PART` | Ephemeral subscription only. No roster or membership event is written. |
| `NICK` | Renames the same attached `AuthorId` via `set_display_name` on joined guilds (a signed `MemberRenamed`). It cannot switch identity because the session is bound to one author for its lifetime. |
| `PRIVMSG #chan` | `post_message_full` with an empty mention list. |
| `+draft/reply=<msgid>` | `reply_to` on `post_message_full`. |
| CTCP `ACTION` | Stored as plain body text. The action flag is lost because the event model has no field for it and the gateway must not add a kind. |
| `+draft/edit=<msgid>` on `PRIVMSG` | `edit_message` after an ownership check. |
| `+draft/delete=<msgid>` on `PRIVMSG`/`TAGMSG` | `delete_message` after an ownership check. |
| `+draft/react=<emoji>` / `+draft/unreact=<emoji>` with `+draft/reply=<msgid>` | `add_reaction` / `remove_reaction`. |
| `+typing` on `TAGMSG` | **Stubbed.** `ovvc-remote` has no `set_typing`; the gateway sends one NOTICE explaining the gap. |
| `CHATHISTORY LATEST` | `history_before(None, limit)`. |
| `CHATHISTORY AFTER` / `BETWEEN` | Bounded scan over `history(scan_limit)`, then filter by event position. `ovvc-remote` has no forward or range page. |
| `msgid` | The ovvc `EventId` hex string. |
| `server-time` | The event's signed `timestamp`. |

History is folded with `ovvc_core::timeline`, so an IRC client sees the same
effective body and tombstones as the GUI. Per-connection dedupe uses the event
id. There is no gateway-side history cache: a reconnect asks the daemon again.

Live `MessageEdited` / `MessageDeleted` events are rendered as NOTICEs that name
the target `msgid`; they are not re-rendered because IRC has no standard
server-to-client edit or delete. Live `ReactionAdded` / `ReactionRemoved` are
sent as TAGMSG when both `message-tags` and `draft/react` are negotiated.

## Security boundary

* **Identity.** The gateway attaches as the daemon's author. Every SASL token
  authenticates access to that one author; a token does not select a different
  `AuthorId`. Multiple IRC clients therefore act as the same ovvc identity, and
  `NICK` can rename that identity but never another person.
* **Read access.** Only guilds the attached author is a member of, and only
  channels the daemon lists as textual, are exposed. A JOIN for anything else
  receives `403 :No such channel`. Direct-message guilds are excluded unless
  named explicitly in `allowed_guilds`.
* **Writes.** The gateway has no event-building code. PRIVMSG, edit, delete and
  reaction all go through `RemoteClient`; the daemon signs them.
* **Limits.** Per-session and per-token limits cover PRIVMSG, TAGMSG and JOIN,
  and a per-token concurrent-session cap is reserved at SASL success. All
  limits are checked before the `RemoteClient` call.
* **Logging.** The gateway never logs message bodies or tokens. The only
  startup output is the bind address, guild/channel counts and whether SASL is
  configured.

## TLS and SASL state

* SASL PLAIN is implemented. The token file is one token per line, optionally
  `label:token`; comparison is constant time. A loopback listener without a
  token file permits unauthenticated clients, because the kernel's peer
  credentials and the local daemon already define the trust boundary.
* **A real TLS listener is not implemented.** `config` rejects every
  non-loopback bind. With a certificate and key plus a token file it returns a
  specific "TLS listener is not implemented" error; without them it returns the
  missing TLS/SASL error. No code path serves cleartext on a public interface.

## Unimplemented / known limits

* TLS listener and certificate loading (explicitly refused, not faked).
* `set_typing` on `ovvc-remote`; TAGMSG typing is a NOTICE stub.
* Forward/range history in `ovvc-remote`; `AFTER`/`BETWEEN` only see the newest
  `history_scan_limit` events.
* No `get_event` on `ovvc-remote`; edit/delete ownership checks scan recent
  history, so a very old target may be reported unsupported.
* Multi-network per connection and per-guild ports. The gateway uses one
  listener and a guild-qualified channel name when names collide.
* CTCP ACTION flag, live edit/delete re-rendering, typing, read markers.
* No automatic re-JOIN of a new channel after a `ChannelCreated` event; a
  restart re-resolves the channel list.
* Channel modes/op levels are not permissions. `MODE` replies are cosmetic.
* No tests were added and the test suite was not run, per this lane's scope.
  Verification was a real daemon + listener + raw-socket transcript (below).

## Verification performed

Throwaway data dir, real `ovvc-daemon`, real `ovvc-irc`, raw Python socket:

1. `CAP LS 302` → capabilities including `sasl=PLAIN`, `draft/chathistory`,
   `draft/reply`, `draft/react`.
2. `CAP REQ` → ACK.
3. `AUTHENTICATE PLAIN` → `AUTHENTICATE +` → `900`/`903`.
4. `NICK`/`USER`/`CAP END` → `001`–`376`.
5. `JOIN #general` → JOIN, `353`, `366`.
6. `PRIVMSG #general :hello from irc e2e run3-…` → live echo with
   `msgid=78215067…`; `ovvc history e2e general` shows the same event id prefix
   and body.
7. `CHATHISTORY LATEST #general * 10` → `BATCH` containing the same `msgid`.
8. `JOIN #not-invited` → `403 #not-invited :No such channel`.
9. `QUIT` → clean close.
