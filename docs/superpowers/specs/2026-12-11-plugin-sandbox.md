# Plugin Sandbox Design

**Status:** Implemented (sandbox + host runtime)

**Date:** 2026-12-11

**Branch:** `plugin-host`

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
| `read-messages` | plugin | daemon IPC (not built yet); declaration only. Also gates the command hook: a plugin reads the command and may ask for a reaction, but never writes an event |
| `read-members` | plugin | daemon IPC (not built yet); declaration only |
| `storage` | plugin | **nothing** — the bwrap profile mounts the plugin dir read-only and has no persistent data dir |
| `network` | plugin | **nothing** — the bwrap profile has no network namespace |
| `ui` | plugin | client (not built yet); declaration only |

There is deliberately no `send-messages` capability. A plugin **cannot post**:
not as itself, and not as the local author. The command hook can only request a
reaction, which the daemon applies as the invoking user through the ordinary
reaction path, and the notification hook can only suppress or allow the local
decision. Removing the capability is a manifest-vocabulary change: a manifest
that still declares `send-messages` is refused as an unknown capability.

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

1. `bubblewrap` — namespaces plus a minimal, populated-by-allowlist root, the strongest default;
2. `None` — no third-party plugin may run.

Landlock and seccomp will be inserted after bubblewrap when they can be
enforced. Detection is injectable by constructing `SandboxSupport` directly
(`SandboxSupport::none()` for the refusal path); there is deliberately no
environment variable that can talk production out of its sandbox.

## The bubblewrap profile

The profile builds a **minimal root**, not a read-only view of the host:

```
bwrap
  --unshare-all --die-with-parent
  --unshare-net --unshare-pid --unshare-ipc --unshare-uts
  --cap-drop ALL
  --tmpfs /                         # empty root
  --tmpfs /tmp                      # private, empty /tmp
  --proc /proc
  --dev /dev
  --ro-bind <plugin-dir> <plugin-dir>
  --ro-bind /bin/sh /bin/sh         # the one script interpreter
  --ro-bind /lib /lib               # loader + libraries, if present
  --ro-bind /lib64 /lib64
  --ro-bind /usr/lib /usr/lib
  --ro-bind /usr/lib64 /usr/lib64
  --clearenv --setenv PATH /usr/bin:/bin
  --chdir <plugin-dir>
  -- <plugin-dir>/<entrypoint>
```

The runtime directories are bound only when they exist on the host. The
environment is cleared, so the plugin inherits no `OVVC_*` variable, no socket
path and no identity material. PID, IPC, UTS, cgroup, user and network
namespaces are all new; `--die-with-parent` ties the plugin's lifetime to the
daemon. The plugin directory is the only host data path named explicitly and it
is read-only.

### Why `--ro-bind / /` was wrong

The first increment used `--ro-bind / /` and called it isolation. It is not.
Read-only blocks writes; it does not block reads. Because a plugin runs as the
same uid as the daemon, every file that uid can read was readable inside the
sandbox: the home directory, the ovvc data directory, the redb store and
`identity.key`. A `0600` file owned by that uid printed its contents. *Host root
is read-only* is a disclosure boundary, not a confinement one.

The fix is to remove the host root entirely (`--tmpfs /`) and bind back only
what a process needs to start. What the plugin can see is then an allowlist, not
a subtractive rule that has to enumerate every secret.

### What is bound, and the rule

| Path | Why |
| --- | --- |
| `<plugin-dir>` | The entrypoint and its files, read-only. |
| `/bin/sh` | The one interpreter provided for shell-script plugins. |
| `/lib`, `/lib64`, `/usr/lib`, `/usr/lib64` | Loader and libraries, read-only, for a dynamically linked entrypoint. |
| `/tmp` | A fresh, empty tmpfs. |
| `/proc`, `/dev` | The namespace's own proc and a minimal dev. |

A **static** entrypoint needs only `<plugin-dir>`. A **dynamically linked**
entrypoint needs the loader and its libraries, which is why those directories
are bound. A **shell script** needs `/bin/sh`, which is bound. `/usr/bin` is not
bound wholesale, so a plugin that calls an external utility must ship a static
binary; it does not silently inherit the host's utilities.

Not present inside the sandbox: `/home`, `$XDG_*`, the ovvc data directory, any
key material, `/etc` (including `/etc/passwd`), `/var`, `/opt`, and the host
root. A future per-plugin data directory must be an explicit, empty, per-plugin
directory, never a bind of anything under the user's home.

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

## Host runtime (library)

`PluginHost` (`crates/ovvc-plugin/src/host.rs`) is the long-lived host built on
top of the same admission and the same `bwrap` profile. It is a **library**:
there is no daemon wiring, no config-file loader, no store handle and no
daemon IPC in this increment. A later lane owns those.

### Lifecycle

* `register` calls [`policy::admit`] — signature, author trust, capability
  allowlist, file hashes — so the host duplicates no policy logic. It refuses a
  duplicate id with `AlreadyRegistered`.
* `start` re-hashes the plugin (`Admitted::verify_files`), chooses the backend
  with `run::confine` (the same `NoSandboxBackend` / `CapabilityNotGrantable`
  rules as `run_plugin`), and spawns exactly one sandboxed process. A second
  `start` returns the distinct error `AlreadyRunning`. The process runs under the
  minimal-root profile above, so a host plugin sees neither the home directory
  nor the ovvc data directory; the earlier `--ro-bind / /` profile was fixed
  before the host shipped.
* `stop` kills and reaps the process. `is_running` reports the state.
* `Drop for PluginHost` terminates every running child, so dropping the host
  leaves no orphan `bwrap` or plugin process.
* A failed plugin is disabled: `start` on it returns `PluginFailed` until the
  host is recreated, rather than retrying in a tight loop.

The host-to-plugin transport is one `HookRequest` JSON line on the plugin's
stdin and one `HookReply` JSON line on its stdout. That is the only wire this
increment defines.

### Budgets: what is real and what is not

| Budget | Enforced? | How |
| --- | --- | --- |
| Per-invocation wall clock | **yes** | `recv_timeout` on the reply channel; an overrun kills the process and reports `HookTimeout`. |
| Reply size | **yes** | The stdout reader refuses a line past `max_output_bytes` with `OutputTooLarge`; stderr is drained through a fixed 4 KiB buffer so a chatty plugin cannot block. |
| Process count | **bounded by construction** | One process per plugin, held by the host; no per-hook fan-out. Not a fork limit inside the PID namespace. |
| Per-plugin memory | **no — refused** | A resident-memory cap needs a cgroup v2 hierarchy the host does not create. `HostConfig::with_memory_limit` is accepted as a declaration but `PluginHost::new` refuses it with `MemoryLimitUnsupported`. The host reports no memory limit because it has none. |

The wall-clock budget is a real wait, not a request the plugin can ignore: the
host stops waiting, kills the sandbox, and moves on.

### Hook set (v1)

Each hook is capability-gated and returns data only:

| Request | Fields | Required capability | Reply payload |
| --- | --- | --- | --- |
| `Command` | `name`, `args`, `author`, `channel` | `read-messages` | `reaction: Option<emoji>` |
| `Decorate` | `text`, `hints` | `read-messages` | render hints |
| `Notify` | `event`, `channel`, `mentions` | `read-messages` | `notify: bool` |
| `Schedule` | `job` | `read-messages` | `accepted: bool` |
| `Moderate` | `event` | `read-messages` | advisory `suggestion` |

Every v1 hook is read-only from the plugin's side. A command reply names an
optional emoji; the daemon adds it as the **invoking user's** reaction through
`add_reaction`, so the invoking identity and its checks govern the write. There
is no message-body variant in `ReplyPayload`, so a command cannot propose text
and the daemon has no command-to-`post_message` path to wire one into. A slash
command with no message to reply to therefore has nothing to react to and is
refused rather than posted.

`HookReply` has no field for a signature, no field naming an author to sign as,
and no field holding an event body to import. That is a compile-time property of
the type, not a convention: the daemon can only read an optional emoji or a
bool from a reply and signs only on behalf of the local author after its own
checks. The outer reply struct also denies unknown fields at decode time, and a
legacy `output` field decodes as "no reaction" because the type has no field to
hold it.

### Deterministic ordering

Every plugin has an explicit `priority`. `dispatch_order` sorts by descending
priority, then ascending plugin id, so two runs with the same registrations
produce the same order. A plugin that times out or crashes is skipped and the
next plugin runs.

### Failure isolation and capability gating

A crashed or timed-out plugin is marked failed and disabled; it is not retried
in a tight loop and it never aborts the dispatch of other plugins. Before a
plugin is contacted, three gates must pass, each recorded as a `SkipReason`
when it does not: the guild has not disabled the hook kind, the plugin's
manifest declares the hook's capability, and the guild's `HookGrants` grants
it. Admission already applied the `PolicyFloor` allowlist, so this is a second,
independently tighten-able gate.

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

== 4. run under bubblewrap (old profile; see the P1 finding below) ==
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

### P1: `--ro-bind / /` disclosed the home directory (fixed)

The old profile's exact root arguments were:

```
bwrap ... --ro-bind / / --tmpfs /tmp --proc /proc --dev /dev \
  --ro-bind <plugin-dir> <plugin-dir> ...
```

Read-only is a write barrier, not a read barrier. Running as the same uid, the
plugin read a `0600` file in the home directory (reproduced on bubblewrap
0.11.1):

```
before (old profile):
$ cat /home/<user>/ovvc-p1-secret.txt     # mode 0600, same uid
TOP-SECRET-HOME-0600
$ ls /home/<user> | head -3
...                                       # the whole home directory was listable
```

The fixed root is `--tmpfs /` plus explicit read-only binds. The same probe now
reports:

```
after (minimal root):
secret=absent data=absent
```

The regression test is
`tests/sandbox_profile.rs::sandbox_hides_home_secret_and_data_dir`: it creates a
`0600` file and a stand-in `data/identity.key` under `$HOME`, then asserts both
paths are absent inside the sandbox. It **fails** on the old profile
(`secret=visible data=visible`) and passes on the new one. The same file also
asserts the plugin directory is readable and read-only, the network namespace
has no host interface, and a dynamically linked entrypoint still runs.
`profile_arguments_are_minimal` pins the argv itself.

Still visible inside the sandbox, by design: the plugin directory (read-only),
`/bin/sh`, `/lib`, `/lib64`, `/usr/lib`, `/usr/lib64` (read-only), an empty
`/tmp`, the namespace's own `/proc`, and a minimal `/dev`. Not visible: the host
root, `/home`, `$XDG_*`, the ovvc data directory, key material, `/etc`,
`/var` and `/opt`.

## What remains

* **Landlock and seccomp enforcement.** Both are detected only. The next step
  is a small syscall wrapper applied in the child before `exec`:
  a Landlock ruleset granting no filesystem access beyond the plugin
  directory, and a seccomp filter for the syscall set a plugin actually needs.
  A test-only probe must not be the thing that claims enforcement.
* **A per-plugin data directory** for `Storage`: a writable bind, sized and
  quota'd, so `Storage` can stop being refused.
* **The daemon side beyond commands and notifications.** The daemon loads
  configured plugins (`PluginRuntime`) and dispatches the command and notify
  hooks. There is still no IPC channel carrying `read-members` / `ui` to a
  plugin, and scheduled jobs and moderation are not dispatched. The
  declarations above are not honoured beyond those two hooks.
* **The signed guild allowlist.** `SignedAllowlist` needs the
  `plugin_allowlist_hash` / `plugin_allowlist_sequence` document that
  `PluginPolicy` already reserves fields for. `PolicyFloor` is the shape that
  document will populate; the signature and sequence checks are not written.
* **Plugin lifecycle.** The host has register/start/stop and Drop teardown,
  plus a real wall-clock and output budget. Still missing: install, upgrade,
  uninstall, health check, log capture, CPU/file-descriptor process-count
  limits inside the PID namespace, memory (cgroup), and a restart policy beyond
  "disabled until the host is recreated".
* **A check-to-exec race.** Admission hashes a file and `exec` opens it again,
  so a directory writable by the plugin's own author can be swapped in between.
  `Admitted::verify_files` shrinks the window (the host re-hashes immediately
  before `start`) but does not close it; a root-owned plugin directory, or exec
  through an already-open fd, is what closes it.
* **Non-Linux hosts.** The probe reads `/proc` and `/sys`, the profile is
  bubblewrap, and the gate is Linux-only; Windows and macOS need their own
  backends (AppContainer/Job Objects, `sandbox_init`) and are not scoped here.

## Verification

`cargo test -p ovvc-plugin`, `cargo check --workspace` and
`cargo fmt --all -- --check` are clean. The host evidence is the
`crates/ovvc-plugin/tests/host.rs` integration suite, not a scratch example:
it covers deterministic ordering, a real `bwrap` `Command` reply, wall-clock
timeout with kill-and-continue, crash isolation and disablement, capability
gating, `Drop` process teardown via `pgrep`, the admission refusals, and the
refusal of a memory cap the host cannot enforce. The daemon wiring evidence is
`crates/ovvc-daemon/tests/plugin_wire.rs`: a signed plugin's command adds the
invoking user's reaction and writes no message, a plugin without
`read-messages` is refused, a stock config still posts slash text unchanged,
and the notification rule only changes the local decision.

The sandbox profile evidence is `crates/ovvc-plugin/tests/sandbox_profile.rs`:
`profile_arguments_are_minimal` always runs, and the process tests cover the
`0600` home-secret / data-dir disclosure regression, the readable read-only
plugin directory, the isolated network namespace, and a dynamically linked
entrypoint. Process tests skip cleanly when `bwrap` is unavailable and all run
under a hard timeout.
