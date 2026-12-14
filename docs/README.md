# Documentation

Last updated: 2026-12-14.

Start with [README.md](../README.md) for the build and first-run steps. The
changelog is the authoritative feature list for each release. Some design
records still describe an earlier milestone; where a status or a number
disagrees with the changelog or the source, the changelog and the source win.
The documents below describe the design and the current contracts.

## Design and contracts

* [Architecture](ARCHITECTURE.md) — process model, crate map, event log,
  networking, control and media planes.
* [Protocol](PROTOCOL.md) — the signed event log, peer sync, control plane and
  local IPC.
* [Protocol and format versions](VERSIONS.md) — the pinned wire, format and SDK
  versions.
* [Media](MEDIA.md) — call state, topology, hub election, packet formats and
  audio backends.
* [Video RTP and end-to-end encryption](video-rtp-e2ee.md) — the VP9 packet and
  sealing design.

## Project

* [Roadmap](ROADMAP.md) — the current release line, next work and non-goals.
* [Manual testing](MANUAL-TESTING.md) — the by-hand pass for the sealed UDP
  media path.
* [Branching and review](BRANCHING.md) — protected `main`, topic branches,
  required checks and merge rules.
* [Versioning](VERSIONING.md) — Semantic Versioning and the release runbook.
* [Releases](RELEASES.md) — the published-version index.

## Historical records

`superpowers/plans/` and `superpowers/specs/` are design and parity records
from earlier work. They are kept for history and can lag the current tree; use
the changelog, the source and the contracts above when they disagree.
