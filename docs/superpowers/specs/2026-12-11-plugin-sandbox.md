# Plugin Sandbox Design

**Status:** Implemented (first increment)

**Date:** 2026-12-11

**Branch:** `plugin-sandbox`

**Crate:** `crates/ovvc-plugin`

## Intent

Give the daemon a way to answer one question honestly: may this third-party
plugin run, and under what confinement? The crate carries the signed manifest,
the policy floor that admits it, the host probe that reports which confinement
mechanisms exist, and the one code path that actually starts a plugin process.

The v1.0.0 release gate names the behaviour this exists to prove: *"plugin
sandbox refuses third-party plugins when bubblewrap/Landlock/seccomp is
unavailable."* That refusal is the shipped default, not a fallback.

## Manifest shape

`PluginManifest` is the whole contract. It is serialised with
`deny_unknown_fields`, so a misspelt key is an error rather than a setting that
silently does nothing.

| Field | Type | Meaning |
| --- | --- | --- |
| `name` | string | Plugin name, 1–64 lowercase letters, digits, `-`, `_`. |
| `version` | string | Plugin version, 1–32 ASCII alphanumerics and `.`, `-`, `+`. |
| `author` | string | Ed25519 public key, 64 lowercase hex characters. |
| `entrypoint` | string | The one file the host starts, relative to the plugin directory. |
| `capabilities` | `[string]` | What the plugin asks to be allowed to do. |
| `files` | `{string: string}` | Every shipped file → its blake3 hash, lowercase hex. |
| `abi` | `u16` | The plugin ABI the manifest targets. This build supports `1`. |

```json
{"name":"hello","version":"0.1.0","author":"ea4a…d22c","entrypoint":"plugin.sh","capabilities":["read-messages"],"files":{"plugin.sh":"5e45…d791"},"abi":1}
```

### Canonical encoding

The signature covers `MANIFEST_SIGNING_DOMAIN` (`ovvc-plugin-manifest-v1\0`)
followed by the canonical JSON encoding of the manifest:

* struct fields in declaration order, as listed above;
* `files` in sorted-name order (a `BTreeMap`);
* `capabilities` in `Capability::ALL` order, without duplicates (a bitset);
* no insignificant whitespace, no floating-point values.

Decoding and re-encoding a manifest reproduces the exact signed bytes, which is
why a single changed byte in any field fails verification. The domain
separator is frozen independently of `ABI_VERSION`, so a future manifest format
gets a new string instead of making old signatures replayable against a new
encoding.

`SignedManifest` is the transport envelope: the manifest plus the 64 detached
signature bytes. The signature is not inside the signed bytes, so it covers
exactly the manifest. Verification is `verify_strict` against the key in the
manifest's own `author` field; that proves integrity and authorship, not trust.

### Paths and hashes

Every path in a manifest is relative, uses `/`, and is refused if it is
absolute, contains a `.`/`..`/empty component, a backslash, a NUL or a drive
prefix. At admission a path is resolved with `canonicalize` and refused if it
lands outside the plugin directory, so a symlink cannot smuggle a file in.
`record_files` refuses symlinks and special files outright, because what is
signed has to be the bytes that run. The entrypoint must itself be one of the
hashed files.

## Capability model

A capability is a **declaration**, and three different gates read it:

1. the manifest lists what the plugin wants;
2. the caller's `PolicyFloor.allowed_capabilities` is the allowlist — a request
   outside it is refused with `CapabilityNotAllowed`;
3. the selected sandbox profile decides which accepted capabilities it can
   actually honour — `Sandbox::grants` — and a mismatch is refused with
   `CapabilityNotGrantable`, never silently ignored.

| Capability | Declared by | Enforced by this increment |
| --- | --- | --- |
| `read-messages` | plugin | daemon IPC (not built yet); declaration only |
| `send-messages` | plugin | daemon IPC (not built yet); declaration only |
| `read-members` | plugin | daemon IPC (not built yet); declaration only |
| `storage` | plugin | **nothing** — the bwrap profile mounts the plugin dir read-only and has no persistent data dir |
| `network` | plugin | **nothing** — the bwrap profile has no network namespace |
| `ui` | plugin | client (not built yet); declaration only |

`CapabilitySet` is a `u8` bitset so subset checks are one mask operation, with
a deterministic sorted encoding. `Storage` and `Network` are OS-level rights
the current profile cannot deliver, so `run_plugin` refuses a manifest that
asks for either. That is deliberately blunt: a plugin that needs durable state
waits for the per-plugin data directory, rather than believing it has storage
it does not.

## Policy floor

`PolicyFloor` is supplied by the caller and never read from the plugin:

```rust
PolicyFloor::new(&trusted_authors, allowed_capabilities)
```

The daemon will merge `ovvc_core::PluginPolicy` and `ClientPolicyFloor` into
this value; `ovvc-plugin` only evaluates it and depends on no other workspace
crate. Admission runs these checks in this order, each with its own
`PluginError` variant:

1. manifest shape and `abi` → `UnsupportedAbi { declared, supported }`;
2. signature over the canonical bytes → `Unsigned(len)` if it is not 64 bytes,
   `BadSignature` if it does not verify;
3. signature key on the trusted-author list → `UntrustedAuthor(hex)`;
4. every requested capability inside the allowlist →
   `CapabilityNotAllowed { capability }` (first offender in canonical order);
5. every declared file resolves, exists and hashes to the manifest value →
   `MissingFile { name }`, `FileHashMismatch { name, expected, actual }`,
   `PathEscape(path)`.

`Admitted` hands the caller the resolved directory and entrypoint plus
`verify_files`, which re-hashes everything so a caller can close the
check-to-exec window immediately before starting the process.

## Backend detection versus enforcement

`SandboxSupport::detect()` probes three mechanisms and reports
`Available { detail }` or `Unavailable { reason }` for each:

| Backend | Probe | Enforcement today |
| --- | --- | --- |
| `bubblewrap` | `bwrap --version`, then `bwrap --help` must list `--unshare-all` and `--die-with-parent` | **enforced** — `run_plugin` execs through it |
| `landlock` | `landlock` appears in `/sys/kernel/security/lsm` | **detected only** |
| `seccomp` | the `Seccomp:` field in `/proc/self/status` (mode 0–3) | **detected only** |

**Landlock and seccomp are detected, not enforced.** Reporting `landlock` or
`seccomp` as available says the kernel exposes the mechanism on this host. It
does not say this crate uses it. Enforcing Landlock needs a
`landlock_create_ruleset` / `landlock_add_rule` / `landlock_restrict_self`
wrapper in the child before `exec`; enforcing seccomp needs a filter installed
with `prctl`/`seccomp` in the same place. Until that syscall wrapper exists, a
host whose only confinement is Landlock or seccomp has **no usable backend**,
and `best()` returns `None` there. `seccomp: Seccomp: 0` on this host is
reported as available-with-mode-0 precisely so the report never implies a
filter is installed.

### Selection order

`SandboxSupport::best()` walks a documented order and returns the first
available backend:

1. `bubblewrap` — namespaces plus a read-only root, the strongest default;
2. `None` — no third-party plugin may run.

Landlock and seccomp will be inserted after bubblewrap when they can be
enforced. Detection is injectable by constructing `SandboxSupport` directly
(`SandboxSupport::none()` for the refusal path); there is deliberately no
environment variable that can talk production out of its sandbox.

## The bubblewrap profile

Fixed argv, with the plugin directory bound onto itself after the private
`/tmp` so a plugin installed under `/tmp` still exists inside:

```
bwrap
  --unshare-all --die-with-parent
  --unshare-net --unshare-pid --unshare-ipc --unshare-uts
  --cap-drop ALL
  --ro-bind / /
  --tmpfs /tmp
  --proc /proc
  --dev /dev
  --ro-bind <plugin-dir> <plugin-dir>
  --clearenv --setenv PATH /usr/bin:/bin
  --chdir <plugin-dir>
  -- <plugin-dir>/<entrypoint>
```

The environment is cleared, so the plugin inherits no `OVVC_*` variable, no
socket path and no identity material. The host root is read-only; `/tmp` is a
fresh tmpfs; PID, IPC, UTS, cgroup, user and network namespaces are all new;
`--die-with-parent` ties the plugin's lifetime to the daemon. The plugin
directory is the only host path named explicitly and it is read-only.

## Refuse by default

`run_plugin` has two rules and no exceptions:

* admission runs first, so an unsigned, untrusted, mis-versioned or
  hash-mismatched plugin never reaches an `exec` — even when a backend is
  available;
* a third-party plugin never runs without a backend that can contain it; with
  no backend the call fails with the stable error **`no sandbox backend
  available`**.

This crate has no unconfined path. The daemon's built-in engines are not
plugins and never pass through `run_plugin`, so there is no first-party bypass
to gate.

## Evidence (real runs, 2026-12-11)

Host: Linux, `bubblewrap 0.11.1`, `/sys/kernel/security/lsm` =
`lockdown,capability,landlock,yama,apparmor,bpf,ima,evm`,
`/proc/self/status` `Seccomp: 0`.

```
== 1. signature ==
author:          ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c
canonical bytes: 289 "ovvc-plugin-manifest-v1\0{\"name\":\"hello\",\"version"
signature:       64 bytes, starts [29, 30, 4a, 74, c7, 4a, 58, 2c]
verify:          ok
json round-trip: canonical bytes identical: true
tampered:        refused: manifest signature is invalid

== 2. file hash mismatch ==
run:             refused: plugin.sh expected 5e45ec2b…36d791 got afa38998…01ef77

== 3. sandbox support on this host ==
bubblewrap: available (bubblewrap 0.11.1; --unshare-all and --die-with-parent present)
landlock: available (landlock listed in /sys/kernel/security/lsm)
seccomp: available (Seccomp: 0 (no filter installed in this process))
best: bubblewrap

== 4. run under bubblewrap ==
status: exit status: 0
stdout:
plugin: hello from /tmp/ovvc-plugin-demo-88547/hello
plugin: host root read-only
plugin: curl exit 7: curl: (7) Failed to connect to 1.1.1.1 port 80 after 0 ms: Could not connect to server

== 4b. the same profile refuses a plugin that declares network ==
run:             refused: the bubblewrap sandbox profile cannot grant capability network

== 5. no backend available ==
bubblewrap: unavailable (forced to none by the caller)
landlock: unavailable (forced to none by the caller)
seccomp: unavailable (forced to none by the caller)
best: none
run:             refused: no sandbox backend available

== 6. unsigned plugin, backend available ==
run:             refused: manifest is unsigned: expected 64 signature bytes, got 0

== 6b. signed by a key the floor does not trust ==
run:             refused: plugin author fd17…9f618 is not trusted by the policy floor

== 7. abi mismatch ==
run:             refused: manifest abi 2 is not supported by this build (supported: 1)
```

The plugin script echoed, found the host root read-only, and its `curl` to
`1.1.1.1:80` failed with `Could not connect to server` because
`--unshare-net` gives it no interface at all — not a DNS failure and not a
firewall rule.

## What remains

* **Landlock and seccomp enforcement.** Both are detected only. The next step
  is a small syscall wrapper applied in the child before `exec`:
  a Landlock ruleset granting no filesystem access beyond the plugin
  directory, and a seccomp filter for the syscall set a plugin actually needs.
  A test-only probe must not be the thing that claims enforcement.
* **A per-plugin data directory** for `Storage`: a writable bind, sized and
  quota'd, so `Storage` can stop being refused.
* **The daemon side.** No plugin loader, no manifest parser call site, no
  `PluginManager`, no `ovvc-config` wiring, and no IPC channel carrying
  `read-messages` / `send-messages` / `read-members` / `ui` to a plugin. The
  declarations above are not honoured by anything yet.
* **The signed guild allowlist.** `SignedAllowlist` needs the
  `plugin_allowlist_hash` / `plugin_allowlist_sequence` document that
  `PluginPolicy` already reserves fields for. `PolicyFloor` is the shape that
  document will populate; the signature and sequence checks are not written.
* **Plugin lifecycle.** No install, upgrade, uninstall, health check, log
  capture, resource limits (memory, CPU, file descriptors, process count) or
  restart policy. `run_plugin` starts one process and captures its output.
* **A check-to-exec race.** Admission hashes a file and `exec` opens it again,
  so a directory writable by the plugin's own author can be swapped in between.
  `Admitted::verify_files` shrinks the window but does not close it; a
  root-owned plugin directory, or exec through an already-open fd, is what
  closes it.
* **Non-Linux hosts.** The probe reads `/proc` and `/sys`, the profile is
  bubblewrap, and the gate is Linux-only; Windows and macOS need their own
  backends (AppContainer/Job Objects, `sandbox_init`) and are not scoped here.

## Verification

`cargo check -p ovvc-plugin`, `cargo check --workspace` and
`cargo fmt --all -- --check` are clean. No tests are added in this parallel
window, per the release gate; the evidence above is a real run of a scratch
example, which is deleted rather than committed.
