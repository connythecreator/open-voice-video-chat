# Copilot review instructions

OVVC is a local-first, peer-to-peer group chat and call app. One `ovvc-daemon`
per user owns identity, store and networking; the GUI, TUI, CLI and IRC gateway
are clients over a uid-checked local socket. Every durable change is a signed
event in an append-only log. A relay is optional; a central account or central
message store is a non-goal.

When reviewing a pull request, prioritise:

## Security and invariants

- Events, control frames, blobs and IPC frames are bounded, parsed and
  signature-checked before state changes.
- The store verifies version, guild/channel relationship, `seq`/`prev`, Lamport
  range, size caps and canonical postcard re-encoding before indexing.
- The daemon checks the frontend peer's OS uid; no frontend opens the store.
- No unsigned side channel, no required server or account, no secret, personal
  path or machine-specific path in the tree.
- Media keys are fresh per call, epoch-scoped, replay-guarded, and media stays
  refused until key confirmation. A plugin cannot write an event or own an
  identity.

## Wire and version compatibility

- A protocol field, op or event change needs the matching version and pin
  updates (`Cargo.toml`, `SDK_VERSION`, `docs/VERSIONS.md`).
- Do not silently change canonical encoding, event kinds or control frames;
  older peers must refuse at the boundary rather than misinterpret.
- Treat a new dependency as a supply-chain change: check its licence, its
  maintenance state and the audit result before accepting it.

## Platform parity

- Windows must stay green. Do not add a Unix-only assumption to a shared crate
  or a test that hard-codes a Unix socket, a developer home directory or a
  display server.
- A new platform backend needs the cross-check and a real-device or documented
  environment note.

## Evidence

- A feature is done only when the documented user path reaches it, the daemon
  enforces it, and a real test proves it. Compile-only or render-only is not
  enough.
- Multi-daemon, media and GUI changes need the corresponding real-process,
  loopback or render test. Ask for the command and platform in the PR.

## Runtime discipline

- No blocking work on the async runtime; plugin calls stay off the executor and
  inside their timeout. Queues, buffers and frame sizes stay bounded.
- Do not add a network call or a service dependency to a local-first path.

## Do not flag

- Formatting debt outside the changed files; CI gates changed files and reports
  workspace debt separately.
- The generated `docs/ERRORS.md`; regenerate it from `errors.rs`, never hand-edit.
- Vendored crates under `vendor/`; each carries its own patch note.
- `ovvc-erasure` being unwired; it is a future lane, not a shipped path.
- A missing feature that is explicitly marked `planned` or refused in the
  roadmap or matrix.

## Merge policy

Squash only. Required checks must be green. Never force-push `main`. Address
blocking review comments or explain why they do not apply. Copilot review is
advisory and does not replace the required CI checks.
