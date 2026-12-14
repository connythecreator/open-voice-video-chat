# Capacity benchmarks

This directory holds the reproducible capacity measurement lane for ovvc's
store and event model. It measures what this tree actually does today. It does
**not** publish a Discord-scale member cap, a star-call size, or an
erasure/GC number; see [Limits](#limits-what-this-does-not-prove).

The harness is the `ovvc-bench` workspace crate (`crates/ovvc-bench`). It is a
plain binary plus a small library rather than a criterion suite: each number is
a wall-clock observation of the real `ovvc_store::Store` through
`ovvc_core::Storage`, and criterion would add a dependency without changing
what is observed.

## Commands

Build and run the smoke shape (the one used for the committed benchmark
report; designed to finish in under two minutes on a current desktop):

```sh
cargo run --release -p ovvc-bench -- run --mode smoke
```

Run a larger, still bounded shape:

```sh
cargo run --release -p ovvc-bench -- run --mode full
```

Override any part of the shape:

```sh
cargo run --release -p ovvc-bench -- run --mode smoke \
  --guilds 1 --channels 1 --members 1 --events 500 --no-write
```

Self-check (unit tests, doc test and an end-to-end tiny run):

```sh
cargo test -p ovvc-bench
```

The two-daemon convergence slice is intentionally deferred; the subcommand
reports the plan and exits with status 2 so automation cannot mistake it for a
measurement:

```sh
cargo run -p ovvc-bench -- sync-convergence
```

## Output

Results are written under `benchmarks/results/<UTC timestamp>/`:

* `result.json` — the machine-readable result, schema version 1;
* `summary.md` — the same observations as a Markdown summary.

Generated result directories are ignored by git. `benchmarks/results/README.md`
is checked in; there is no checked-in result to go stale.

Every JSON result records:

* the commit, branch and whether tracked files were dirty;
* the build profile (`debug` or `release`) and `rustc --version`;
* the CPU model (`/proc/cpuinfo` on Linux, `sysctl` on macOS), logical CPUs
  available to the process (including a `taskset` mask), host logical CPUs,
  one-minute load average where available, OS and architecture;
* the effective configuration and an exact `cargo run` command to reproduce it;
* the measured metrics below.

## What is measured

The run creates a throwaway store, then:

1. **Setup** — creates `--guilds` guilds, each with `--channels` text channels
   (including `general`) and `--members` identities on the roster.
2. **Append** — appends `--events` messages round-robin across guilds,
   channels and member authors using `Storage::post_message`. This is the
   local write path: hybrid Ed25519 + ML-DSA-65 signing, one fsynced log record
   per event, and one redb index commit per event. It reports events/s and the
   per-event latency p50/p95/p99.
3. **Recent-message reads** — calls `Storage::history(guild, channel,
   --read-limit)` over every channel for `--read-rounds` passes and reports
   reads/s plus p50/p95/p99 latency. `history` verifies each returned event, so
   the figure includes signature verification.
4. **Ordered guild scan** — walks every guild's whole log with
   `Storage::events_after` in `--page-size` pages and reports events/s. This
   also verifies every event, so it is an indexed ordered read plus
   verification, not a raw disk read.
5. **Storage** — recursively counts the store root and splits it into event
   segment bytes under `guilds/`, the meta shard (`index.redb`), per-guild
   index shards under `shards/`, and attachment blob shards under `blobs/`.
   It reports total size, bytes per appended event (including index growth),
   log bytes per event (the only directly observable encoded-size average),
   and shard/segment file counts.
6. **Open** — reopens the store with `Store::open` after setup and again after
   the append run, and records the wall time. Recovery opens every guild shard
   and event log, so this is the observed open cost at the configured shape.
   The per-guild first read after the open is also recorded, but it is labelled
   as a warm read because the open already touched each shard.

The harness is deterministic in shape: identities are derived from the fixed
`--seed`, event distribution is round-robin, and the body is a fixed byte
string. Event ids and timestamps necessarily vary between runs because
`post_message` uses the wall clock.

## Configuration

| Flag | Smoke default | Full default | Meaning |
| --- | ---: | ---: | --- |
| `--mode` | `smoke` | `full` | Starting defaults |
| `--guilds` | 3 | 10 | Guilds (communes) in one store |
| `--channels` | 3 | 5 | Text channels per guild, including `general` |
| `--members` | 3 | 10 | Member identities per guild that author messages |
| `--events` | 2,000 | 50,000 | Message events appended after setup |
| `--read-limit` | 50 | 100 | Recent-message read window |
| `--read-rounds` | 5 | 10 | Passes over every channel |
| `--page-size` | 500 | 500 | Scan page size |
| `--open-samples` | 3 | 5 | Reopens per open checkpoint |
| `--body-bytes` | 64 | 256 | Message body length |
| `--disk-budget-mb` | 2,048 | 2,048 | Hard live-store cap |

`--members` is identities **per guild**, so total identities are
`guilds × members`. Total events in the store are `setup events + --events`;
setup writes three events per guild, one per extra channel and one per
non-founder member.

The run refuses up front when the projected size (`total events × 8 KiB`, a
deliberately conservative estimate for the hybrid signature envelope plus
index rows) exceeds `--disk-budget-mb`, and checks the live directory size
about twenty times during the append loop. Hard caps also prevent a mistyped
run: 1,000,000 events, 256 guilds, 128 channels per guild, 256 members per
guild, 4,096 total identities/channels, 4 KiB body.

Pass `--data-dir <path>` to place the throwaway store on a particular
filesystem, `--keep-data` to inspect it afterwards, and `--output-dir <path>`
to change where results are written. By default the store is created under the
OS temporary directory and removed at the end of the run, including on an
error path.

## Hardware caveat

These results are host-specific. A capacity figure from one machine does not
transfer to another filesystem, CPU, or build profile. The JSON records the
commit, profile, rustc version and CPU model so a comparison is at least
traceable. In particular:

* the default data directory is often `tmpfs`; pass `--data-dir` on the
  filesystem you actually care about before reading the byte figures as a
  disk-layout result;
* run on an otherwise idle host;
* on a shared host, pin the process to a few cores (`taskset -c 0-3` on
  Linux) so another build or agent cannot move the number by 4×. The JSON
  records the one-minute load average anyway, but stable repeats on the same
  host are the useful comparison;
* use `--release` for a number that can be compared with another release run;
  debug figures are structurally useful but not comparable;
* page cache is warm after setup, so append/read latencies are not cold-start
  device latencies.

## Limits: what this does not prove

* **No two-daemon sync convergence.** The next slice needs the daemon IPC
  harness: two stores, two libp2p nodes on loopback, a real event propagated
  from A to B, and a wall-clock wait on observable state. This slice reports
  the plan instead of inventing a number.
* **No star-call size.** Star calls are a media-plane fan-out question. This
  harness does not start a call, allocate an SFU, or claim a participant cap.
* **No erasure coding or GC.** Neither is implemented in this tree, so there
  is nothing to measure. Store size is the plain replicated log plus index.
* **No 25M-member guild.** Discord's published community cap is a product
  target, not a measured property here. No member cap is inferred from this
  run.
* **No peer import throughput.** The local `post_message` write path is
  measured. The signed-event import path (`import_event`, batched log append
  and one fsync per page) is a separate measurement and is not inferred from
  the local write rate.
* **No multi-machine replication, network effects, durability/fault injection,
  or long-run compaction.** This is one host, one process, a bounded run.
* **Read and scan figures include signature verification.** They are
  end-to-end API costs, not raw filesystem reads.
* **No capacity conclusion.** A single measured shape is a data point. Vary
  `--guilds`, `--channels`, `--members` and `--events` across runs to build a
  curve; do not turn one point into a cap.
