# Address-class policy: source-aware, not a blanket ban

Date: 2026-12-11
Status: implemented on `addr-policy`

## Why the blanket ban was wrong

`91c9938` implemented SECURITY.local.md §16.2 (7) by denying loopback,
RFC1918, link-local, ULA and unspecified targets for *every* dial. The
motivating threat is narrow: a remote or untrusted peer must not be able to
make this node connect to a service on its **own host** (the SSRF / port-scan
shape). The blanket version also blocked the product's primary topology —
two guild peers on the same home or office LAN (`192.168.x.x`, `10.x`,
`fc00::/7`) — and filtered mDNS-discovered peers out of `replace_known_addrs`
and `dial_peer_addrs`. Serverless peer-to-peer guilds mostly run on LANs, so
the fix broke the common case while barely narrowing the threat.

## The source-aware rule

The classifier is split into two questions:

- `is_own_host_target(address)` — loopback (`127.0.0.0/8`, `::1`),
  unspecified (`0.0.0.0`, `::`), their IPv4-mapped forms, and the obvious
  `localhost` / `*.localhost` DNS spellings. These are the SSRF-shaped
  targets.
- `is_private_target(address)` — RFC1918, IPv6 ULA (`fc00::/7`) and link-local
  (`169.254/16`, `fe80::/10`). These are legitimate LAN peers.

Which question a call site asks depends on where the address came from:

| Source | Policy |
| --- | --- |
| Peer announcement, DHT record, Identify, mDNS, relay circuits (untrusted) | private and link-local allowed; own-host denied; **DNS denied** |
| `NodeConfig.dial` (invite-derived) and `NodeConfig.relay` (configured) | any class, including loopback and DNS |

`OVVC_NET_ALLOW_LOCAL` remains the single escape hatch: it admits own-host
targets from untrusted sources (and keeps same-host testing working). It does
**not** re-enable peer-supplied DNS names; those are refused outright.

### DNS names

A peer-supplied name defeats a class check. `91c9938` only rejected the literal
`localhost` and `*.localhost`; any other name was accepted unresolved, so a
peer could announce `/dns4/<attacker-domain>/tcp/<port>/p2p/<them>` pointing at
`127.0.0.1` or a LAN service. The address can also change between the check and
the dial (DNS rebinding), so "resolve first, then check" has a TOCTOU window.
The policy therefore refuses DNS targets from untrusted sources outright: a
name that cannot be class-checked is not a name a stranger gets to pick.
Explicitly configured targets (invite / founder / user) keep DNS, because the
user chose that name. The swarm also now enables libp2p's DNS transport, which
the builder previously omitted: without it `/dns*` targets failed as
unsupported, so "configured DNS still works" was not actually true.

## Residual risk

Private and link-local addresses are now dialable from untrusted sources, so a
malicious peer can still cause this node to open TCP connections to LAN hosts
it names (a port or service probe). The impact is bounded by:

- the libp2p Noise handshake and peer-id pinning — the node only completes a
  guild session with the identity it dialled, so a wrong service is not
  adopted as a peer; and
- the per-peer dial cooldown, which rate-limits discovery-driven dials.

A future hardening step is to pin the peer id in the multiaddr and treat a
mismatch as a refusal (already done for invite-derived addresses) plus an
allowlist of LAN ranges per profile. That is out of scope here.

## Tests that must exist before this is "done"

Tests are excluded from this change window. The following must be added before
the policy is considered complete:

1. `is_own_host_target` accepts `127.0.0.1`, `127.1.2.3`, `::1`, `0.0.0.0`,
   `::`, `::ffff:127.0.0.1`, `::ffff:0.0.0.0`, `localhost` and
   `peer.localhost`; rejects public and private IPs.
2. `is_private_target` accepts `10.x`, `172.16-31.x`, `192.168.x`,
   `169.254.x`, `fc00::/7` and `fe80::/10`; rejects public IPs and loopback.
3. `address_allowed` (untrusted) allows RFC1918 and link-local; denies
   loopback and unspecified; denies every `/dns*` address; admits loopback
   only when `allow_local` is set.
4. `replace_known_addrs` keeps RFC1918/link-local peers, drops loopback and
   DNS names from a Hello.
5. `dial_peer_addrs` with `trusted = false` skips an announced loopback and
   dials an announced RFC1918 address; with `trusted = true` it dials a
   loopback configured target.
6. A configured `config.relay` on loopback reserves a circuit without
   `OVVC_NET_ALLOW_LOCAL`.
7. An invite-derived `/dns4/...` target is dialled; a Hello/DHT/Identify
   `/dns4/...` announcement is refused.
8. A two-process test (or the manual run recorded with this change) that
   starts two daemons on loopback and shows: untrusted loopback refused
   without the env var, accepted with it, an RFC1918 peer still connects, and
   a message posts both ways.
