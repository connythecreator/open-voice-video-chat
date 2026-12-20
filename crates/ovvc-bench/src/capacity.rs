use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use ovvc_core::{GuildId, Identity, Storage, SyncCursor};
use ovvc_store::Store;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;

use crate::config::BenchConfig;
use crate::report::{
    AppendReport, BenchReport, DeferredMeasurement, OpenReport, OpenSample, ReadsReport,
    RecentReadsReport, SCHEMA_VERSION, ScanReport, SetupReport, StorageReport, StorageSnapshot,
};
use crate::stats::{LatencySummary, rate_per_second};
use crate::sync_probe::DEFERRED_SYNC_REASON;
use crate::system;

#[derive(Default)]
pub struct RunOptions {
    pub data_dir: Option<PathBuf>,
    pub keep_data: bool,
}

struct GuildState {
    id: GuildId,
    channels: Vec<ovvc_core::ChannelId>,
}

/// Remove the throwaway store when the run ends, including on an error path.
struct DataGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for DataGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub fn run_capacity(config: &BenchConfig, options: &RunOptions) -> Result<BenchReport> {
    config.validate().map_err(anyhow::Error::msg)?;

    let generated_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .context("format the run timestamp")?;
    let environment = system::capture();

    let data_path = prepare_data_dir(options.data_dir.as_deref())?;
    let guard = DataGuard {
        path: data_path.clone(),
        keep: options.keep_data,
    };

    let identities = build_identities(config.seed, config.guilds, config.members);
    let body = "x".repeat(config.body_bytes);

    // --- setup ---------------------------------------------------------
    let setup_start = Instant::now();
    let guilds = {
        let mut store = Store::open(&data_path).context("open the empty store")?;
        let mut guilds = Vec::with_capacity(config.guilds);
        for guild_index in 0..config.guilds {
            let guild_identities = &identities[guild_index * config.members..][..config.members];
            let founder = &guild_identities[0];
            let created = store
                .create_guild(&format!("bench-{guild_index:03}"), founder)
                .with_context(|| format!("create guild {guild_index}"))?;
            let mut channels = Vec::with_capacity(config.channels);
            channels.push(created.general.id);
            for channel_index in 1..config.channels {
                let channel = store
                    .create_channel(
                        created.guild.id,
                        &format!("bench-{channel_index:03}"),
                        founder,
                    )
                    .with_context(|| {
                        format!("create channel {channel_index} in guild {guild_index}")
                    })?;
                channels.push(channel.id);
            }
            for (member_index, identity) in guild_identities.iter().enumerate().skip(1) {
                store
                    .append_member_joined(
                        created.guild.id,
                        &format!("member-{member_index:03}"),
                        identity,
                    )
                    .with_context(|| format!("add member {member_index} to guild {guild_index}"))?;
            }
            guilds.push(GuildState {
                id: created.guild.id,
                channels,
            });
        }
        let actual_setup_events: usize = guilds
            .iter()
            .map(|guild| store.guild_lamport(guild.id).unwrap_or(0) as usize)
            .sum();
        if actual_setup_events != config.setup_events() {
            bail!(
                "setup wrote {actual_setup_events} events, expected {}; the harness assumption about the creation path is stale",
                config.setup_events()
            );
        }
        guilds
    };
    let setup_seconds = setup_start.elapsed().as_secs_f64();
    let setup_events = config.setup_events();
    let guild_ids: Vec<GuildId> = guilds.iter().map(|guild| guild.id).collect();

    let storage_after_setup = storage_snapshot(&data_path)?;
    let open_after_setup = measure_open(&data_path, &guild_ids, setup_events, config.open_samples)?;

    // --- append --------------------------------------------------------
    let mut store = Store::open(&data_path).context("reopen the store for appends")?;
    let mut append_latencies = Vec::with_capacity(config.events);
    let budget_check_every = (config.events / 20).max(1);
    let append_start = Instant::now();
    for index in 0..config.events {
        let guild = &guilds[index % config.guilds];
        let channel_index = (index / config.guilds) % config.channels;
        let author_index = (index / (config.guilds * config.channels)) % config.members;
        let author = &identities[(index % config.guilds) * config.members + author_index];
        let started = Instant::now();
        store
            .post_message(guild.id, guild.channels[channel_index], &body, author)
            .with_context(|| format!("append event {index}"))?;
        append_latencies.push(started.elapsed());

        if (index + 1) % budget_check_every == 0 && index + 1 < config.events {
            let live = directory_size(&data_path)?;
            if live > config.disk_budget_bytes() {
                bail!(
                    "store reached {live} bytes, over the {}-MiB --disk-budget-mb cap; aborting before more is written",
                    config.disk_budget_mb
                );
            }
        }
    }
    let append_seconds = append_start.elapsed().as_secs_f64();

    // --- recent-message reads -----------------------------------------
    let read_start = Instant::now();
    let mut read_latencies = Vec::new();
    let mut events_returned = 0usize;
    for _round in 0..config.read_rounds {
        for guild in &guilds {
            for channel in &guild.channels {
                let started = Instant::now();
                let events = store
                    .history(guild.id, *channel, config.read_limit)
                    .with_context(|| format!("read history for channel {channel}"))?;
                read_latencies.push(started.elapsed());
                events_returned += events.len();
            }
        }
    }
    let read_seconds = read_start.elapsed().as_secs_f64();

    // --- ordered guild scan -------------------------------------------
    let scan_start = Instant::now();
    let mut pages = 0usize;
    let mut scanned = 0usize;
    for guild in &guilds {
        let mut cursor = SyncCursor::start();
        loop {
            let page = store
                .events_after(
                    guild.id,
                    cursor,
                    config.scan_page_size,
                    config.scan_max_bytes,
                )
                .with_context(|| format!("scan guild {}", guild.id))?;
            pages += 1;
            if page.events.is_empty() {
                break;
            }
            scanned += page.events.len();
            if !page.more {
                break;
            }
            let last = page.events.last().expect("page is not empty");
            cursor = SyncCursor::at(last)?;
        }
    }
    let scan_seconds = scan_start.elapsed().as_secs_f64();
    let total_events = setup_events + config.events;
    if scanned != total_events {
        bail!(
            "guild scan returned {scanned} events, expected {total_events}; the measured store is inconsistent"
        );
    }

    drop(store);

    // --- storage and reopen -------------------------------------------
    let storage_after_events = storage_snapshot(&data_path)?;
    let open_after_events =
        measure_open(&data_path, &guild_ids, total_events, config.open_samples)?;

    let incremental_bytes = storage_after_events
        .total_bytes
        .saturating_sub(storage_after_setup.total_bytes);
    let incremental_bytes_per_event = incremental_bytes as f64 / config.events as f64;
    let total_bytes_per_event = storage_after_events.total_bytes as f64 / total_events as f64;
    let log_bytes_per_event = storage_after_events.event_log_bytes as f64 / total_events as f64;

    let report = BenchReport {
        schema_version: SCHEMA_VERSION,
        generated_at,
        config: config.into(),
        environment,
        setup: SetupReport {
            guilds: config.guilds,
            channels: config.total_channels(),
            members: config.total_identities(),
            events: setup_events,
            seconds: setup_seconds,
        },
        append: AppendReport {
            events: config.events,
            seconds: append_seconds,
            events_per_second: rate_per_second(config.events, append_seconds),
            latency_ms: LatencySummary::from_durations(&append_latencies),
        },
        reads: ReadsReport {
            recent_history: RecentReadsReport {
                window: config.read_limit,
                rounds: config.read_rounds,
                samples: read_latencies.len(),
                events_returned,
                seconds: read_seconds,
                reads_per_second: rate_per_second(read_latencies.len(), read_seconds),
                latency_ms: LatencySummary::from_durations(&read_latencies),
            },
            guild_scan: ScanReport {
                pages,
                events: scanned,
                seconds: scan_seconds,
                events_per_second: rate_per_second(scanned, scan_seconds),
                page_size: config.scan_page_size,
            },
        },
        storage: StorageReport {
            after_setup: storage_after_setup,
            after_events: storage_after_events,
            incremental_bytes_per_event,
            total_bytes_per_event,
            log_bytes_per_event,
        },
        open: OpenReport {
            after_setup: open_after_setup,
            after_events: open_after_events,
        },
        deferred: deferred_measurements(),
        limits: limits(config),
    };

    if options.keep_data {
        eprintln!("kept benchmark data at {}", guard.path.display());
    }

    Ok(report)
}

/// Write `result.json` and `summary.md` under
/// `benchmarks/results/<UTC timestamp>/` (or `output_dir`).
pub fn write_results(report: &BenchReport, output_dir: Option<&Path>) -> Result<PathBuf> {
    let root = match output_dir {
        Some(path) => path.to_path_buf(),
        None => system::repo_root().join("benchmarks/results"),
    };
    fs::create_dir_all(&root)
        .with_context(|| format!("create results directory {}", root.display()))?;

    let timestamp = OffsetDateTime::now_utc()
        .format(format_description!(
            "[year][month][day]T[hour][minute][second]Z"
        ))
        .context("format the results directory timestamp")?;
    let mut dir = root.join(&timestamp);
    let mut suffix = 2;
    while dir.exists() {
        dir = root.join(format!("{timestamp}-{suffix}"));
        suffix += 1;
    }
    fs::create_dir(&dir).with_context(|| format!("create result directory {}", dir.display()))?;

    let json = serde_json::to_string_pretty(report).context("serialise the result")?;
    fs::write(dir.join("result.json"), format!("{json}\n"))
        .with_context(|| format!("write {}", dir.join("result.json").display()))?;
    fs::write(dir.join("summary.md"), report.to_markdown())
        .with_context(|| format!("write {}", dir.join("summary.md").display()))?;
    Ok(dir)
}

fn prepare_data_dir(base: Option<&Path>) -> Result<PathBuf> {
    let base = base
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    fs::create_dir_all(&base).with_context(|| format!("create data root {}", base.display()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = base.join(format!("ovvc-bench-{}-{nanos}", std::process::id()));
    fs::create_dir(&path).with_context(|| format!("create throwaway store {}", path.display()))?;
    Ok(path)
}

/// Deterministic identities: a per-index seed with a fixed domain byte, so two
/// runs on the same commit sign with the same keys.
fn build_identities(seed: u64, guilds: usize, members: usize) -> Vec<Identity> {
    let total = guilds * members;
    let mut identities = Vec::with_capacity(total);
    for index in 0..total {
        let mut raw = [0u8; 32];
        raw[..8].copy_from_slice(&seed.to_le_bytes());
        raw[8..16].copy_from_slice(&(index as u64).to_le_bytes());
        raw[31] = 0xA5;
        identities.push(Identity::from_seed(raw));
    }
    identities
}

fn measure_open(
    root: &Path,
    guild_ids: &[GuildId],
    events: usize,
    samples: usize,
) -> Result<OpenSample> {
    let mut opens = Vec::with_capacity(samples);
    let mut first_reads = Vec::with_capacity(samples * guild_ids.len());
    for _ in 0..samples {
        let started = Instant::now();
        let store = Store::open(root).context("reopen the store for the open measurement")?;
        opens.push(started.elapsed());
        for guild_id in guild_ids {
            let started = Instant::now();
            store
                .list_channels(*guild_id)
                .with_context(|| format!("read channels of guild {guild_id}"))?;
            first_reads.push(started.elapsed());
        }
    }
    Ok(OpenSample {
        guilds: guild_ids.len(),
        events,
        samples,
        store_open_ms: LatencySummary::from_durations(&opens),
        guild_first_read_ms: LatencySummary::from_durations(&first_reads),
    })
}

fn storage_snapshot(root: &Path) -> Result<StorageSnapshot> {
    let mut snapshot = StorageSnapshot {
        total_bytes: 0,
        event_log_bytes: 0,
        index_bytes: 0,
        blob_bytes: 0,
        guild_shard_files: 0,
        blob_shard_files: 0,
        segment_files: 0,
        meta_shard_present: root.join("index.redb").is_file(),
    };
    walk(root, &mut |path, len| {
        snapshot.total_bytes += len;
        if path.starts_with(root.join("guilds")) {
            snapshot.event_log_bytes += len;
            if path.extension().and_then(|value| value.to_str()) == Some("seg") {
                snapshot.segment_files += 1;
            }
        } else if path.starts_with(root.join("blobs")) {
            snapshot.blob_bytes += len;
            if path.extension().and_then(|value| value.to_str()) == Some("redb") {
                snapshot.blob_shard_files += 1;
            }
        } else {
            snapshot.index_bytes += len;
            if path.starts_with(root.join("shards"))
                && path.extension().and_then(|value| value.to_str()) == Some("redb")
            {
                snapshot.guild_shard_files += 1;
            }
        }
        Ok(())
    })?;
    Ok(snapshot)
}

fn directory_size(root: &Path) -> Result<u64> {
    let mut total = 0u64;
    walk(root, &mut |_path, len| {
        total += len;
        Ok(())
    })?;
    Ok(total)
}

fn walk(root: &Path, visit: &mut dyn FnMut(&Path, u64) -> io::Result<()>) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("read directory {}", dir.display()))?
        {
            let entry = entry.with_context(|| format!("read entry in {}", dir.display()))?;
            let metadata = entry
                .metadata()
                .with_context(|| format!("stat {}", entry.path().display()))?;
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                visit(&entry.path(), metadata.len())
                    .with_context(|| format!("account for {}", entry.path().display()))?;
            }
        }
    }
    Ok(())
}

fn deferred_measurements() -> Vec<DeferredMeasurement> {
    vec![
        DeferredMeasurement {
            name: "two-daemon sync convergence",
            status: "deferred",
            reason: DEFERRED_SYNC_REASON.to_string(),
        },
        DeferredMeasurement {
            name: "star-call size",
            status: "out of scope",
            reason: "Star call size is a media-plane fan-out measurement, not a store benchmark. \
                     This slice does not run a call, allocate an SFU, or claim a participant cap."
                .to_string(),
        },
        DeferredMeasurement {
            name: "erasure coding and GC",
            status: "out of scope",
            reason: "Neither erasure-coded storage nor garbage collection is implemented in this \
                     tree, so there is nothing to measure. The store size here is the plain \
                     replicated log plus index."
                .to_string(),
        },
        DeferredMeasurement {
            name: "25M-member guild",
            status: "not attempted",
            reason: "The documented Discord community cap is a product target, not a measured \
                     property of this tree. No member cap is claimed from this run."
                .to_string(),
        },
        DeferredMeasurement {
            name: "peer import / event propagation throughput",
            status: "not in this slice",
            reason: "This run measures local `post_message` writes. The signed-event import path \
                     (`import_event`, batched log append plus one fsync) is a separate measurement \
                     and is not inferred from the local write rate."
                .to_string(),
        },
    ]
}

fn limits(config: &BenchConfig) -> Vec<String> {
    vec![
        format!(
            "Single host, single process, page-cache warm after setup; no multi-machine network \
             replication is exercised. The throwaway store is bounded by a {} MiB cap and is \
             removed at the end of the run unless --keep-data is passed.",
            config.disk_budget_mb
        ),
        "Every returned event is signature-verified by `history`/`events_after`, so read and scan \
         figures include hybrid Ed25519 + ML-DSA-65 verification. Append figures include both \
         signing and the per-event log fsync."
            .to_string(),
        "Percentiles use nearest-rank over the samples taken; they describe this host, this build \
         profile, and this shape, not a hardware-independent capacity number."
            .to_string(),
        "The event log size is the only directly observable encoded-size figure. The public store \
         API does not expose per-record overhead, so `log_bytes_per_event` is a log-size average, \
         not a payload measurement."
            .to_string(),
        "Open times are page-cache dependent: the post-setup open can include first-time redb \
         table creation while a later post-append open hits a warm cache. Compare open figures \
         across shapes on the same host, not across machines."
            .to_string(),
    ]
}
