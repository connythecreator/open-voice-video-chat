use std::fmt::Write as _;

use serde::Serialize;

use crate::config::ConfigReport;
use crate::stats::LatencySummary;
use crate::system::Environment;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub schema_version: u32,
    pub generated_at: String,
    pub config: ConfigReport,
    pub environment: Environment,
    pub setup: SetupReport,
    pub append: AppendReport,
    pub reads: ReadsReport,
    pub storage: StorageReport,
    pub open: OpenReport,
    pub deferred: Vec<DeferredMeasurement>,
    pub limits: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetupReport {
    pub guilds: usize,
    pub channels: usize,
    pub members: usize,
    pub events: usize,
    pub seconds: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppendReport {
    pub events: usize,
    pub seconds: f64,
    pub events_per_second: f64,
    pub latency_ms: LatencySummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentReadsReport {
    pub window: usize,
    pub rounds: usize,
    pub samples: usize,
    pub events_returned: usize,
    pub seconds: f64,
    pub reads_per_second: f64,
    pub latency_ms: LatencySummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub pages: usize,
    pub events: usize,
    pub seconds: f64,
    pub events_per_second: f64,
    pub page_size: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReadsReport {
    pub recent_history: RecentReadsReport,
    pub guild_scan: ScanReport,
}

/// One on-disk observation. Sizes are byte counts from a recursive walk of the
/// store root, not an estimate from the event count.
#[derive(Debug, Clone, Serialize)]
pub struct StorageSnapshot {
    pub total_bytes: u64,
    pub event_log_bytes: u64,
    pub index_bytes: u64,
    pub blob_bytes: u64,
    pub guild_shard_files: usize,
    pub blob_shard_files: usize,
    pub segment_files: usize,
    pub meta_shard_present: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageReport {
    pub after_setup: StorageSnapshot,
    pub after_events: StorageSnapshot,
    /// `(after_events.total - after_setup.total) / appended events`, including
    /// index growth and per-file allocation.
    pub incremental_bytes_per_event: f64,
    /// `after_events.total / all events in the store`, including setup events.
    pub total_bytes_per_event: f64,
    /// Event log bytes divided by all events. This is the closest observation
    /// to an encoded-event size that the public store API exposes.
    pub log_bytes_per_event: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenSample {
    pub guilds: usize,
    pub events: usize,
    pub samples: usize,
    /// Wall time of `Store::open`, which runs recovery and opens every guild
    /// shard and log. Repeated at one shape so the report carries a
    /// distribution rather than a single noisy open.
    pub store_open_ms: LatencySummary,
    /// First read against each guild after the open. The open itself already
    /// opens every guild shard and log during recovery, so this is a warm read
    /// and is named accordingly rather than sold as a cold shard open.
    pub guild_first_read_ms: LatencySummary,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenReport {
    pub after_setup: OpenSample,
    pub after_events: OpenSample,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeferredMeasurement {
    pub name: &'static str,
    pub status: &'static str,
    pub reason: String,
}

impl BenchReport {
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# ovvc capacity benchmark — {} run", self.config.mode);
        let _ = writeln!(out);
        let _ = writeln!(out, "Generated: `{}`", self.generated_at);
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "This is a measurement of the store and event model in this tree. It is not a \
             claim about Discord-scale member caps, star calls, erasure coding or garbage \
             collection."
        );
        let _ = writeln!(out);

        let _ = writeln!(out, "## Environment");
        let _ = writeln!(out);
        let _ = writeln!(out, "| Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(out, "| Commit | `{}` |", self.environment.commit);
        let _ = writeln!(out, "| Branch | `{}` |", self.environment.branch);
        let _ = writeln!(out, "| Dirty tracked files | {} |", self.environment.dirty);
        let _ = writeln!(
            out,
            "| Build profile | {} |",
            self.environment.build_profile
        );
        let _ = writeln!(out, "| rustc | {} |", self.environment.rustc_version);
        let _ = writeln!(out, "| CPU | {} |", self.environment.cpu_model);
        let _ = writeln!(
            out,
            "| Logical CPUs available to process | {} |",
            self.environment.logical_cpus
        );
        let _ = writeln!(
            out,
            "| Host logical CPUs | {} |",
            self.environment.host_logical_cpus
        );
        let _ = writeln!(
            out,
            "| Load average (1 min) | {} |",
            self.environment
                .load_average_1m
                .map(|load| format!("{load:.2}"))
                .unwrap_or_else(|| "unknown".to_string())
        );
        let _ = writeln!(
            out,
            "| OS / arch | {} / {} |",
            self.environment.os, self.environment.arch
        );
        let _ = writeln!(out);

        let _ = writeln!(out, "## Shape");
        let _ = writeln!(out);
        let _ = writeln!(out, "| Field | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(out, "| Guilds | {} |", self.config.guilds);
        let _ = writeln!(
            out,
            "| Channels per guild | {} |",
            self.config.channels_per_guild
        );
        let _ = writeln!(
            out,
            "| Members per guild | {} |",
            self.config.members_per_guild
        );
        let _ = writeln!(out, "| Appended events | {} |", self.config.events);
        let _ = writeln!(out, "| Read window | {} |", self.config.read_limit);
        let _ = writeln!(out, "| Body bytes | {} |", self.config.body_bytes);
        let _ = writeln!(out);
        let _ = writeln!(out, "Reproduce:");
        let _ = writeln!(out);
        let _ = writeln!(out, "```sh");
        let _ = writeln!(out, "{}", self.config.reproduce);
        let _ = writeln!(out, "```");
        let _ = writeln!(out);

        let _ = writeln!(out, "## Results");
        let _ = writeln!(out);
        let _ = writeln!(out, "| Metric | Value |");
        let _ = writeln!(out, "| --- | --- |");
        let _ = writeln!(
            out,
            "| Setup events / seconds | {} / {:.3} |",
            self.setup.events, self.setup.seconds
        );
        let _ = writeln!(
            out,
            "| Event append throughput | {:.0} events/s |",
            self.append.events_per_second
        );
        let _ = writeln!(
            out,
            "| Event append latency p50 / p95 | {:.3} ms / {:.3} ms |",
            self.append.latency_ms.p50_ms, self.append.latency_ms.p95_ms
        );
        let _ = writeln!(
            out,
            "| Recent-message reads ({}-event window) | {:.0} reads/s |",
            self.reads.recent_history.window, self.reads.recent_history.reads_per_second
        );
        let _ = writeln!(
            out,
            "| Recent-message read latency p50 / p95 | {:.3} ms / {:.3} ms |",
            self.reads.recent_history.latency_ms.p50_ms,
            self.reads.recent_history.latency_ms.p95_ms
        );
        let _ = writeln!(
            out,
            "| Guild scan throughput | {:.0} events/s |",
            self.reads.guild_scan.events_per_second
        );
        let _ = writeln!(
            out,
            "| Store size after run ({} events) | {} ({}) |",
            self.config.events + self.setup.events,
            human_bytes(self.storage.after_events.total_bytes),
            self.storage.after_events.total_bytes
        );
        let _ = writeln!(
            out,
            "| Bytes per appended event (incremental) | {:.0} |",
            self.storage.incremental_bytes_per_event
        );
        let _ = writeln!(
            out,
            "| Event log bytes per event | {:.0} |",
            self.storage.log_bytes_per_event
        );
        let _ = writeln!(
            out,
            "| Guild shard files / segment files | {} / {} |",
            self.storage.after_events.guild_shard_files, self.storage.after_events.segment_files
        );
        let _ = writeln!(
            out,
            "| Store open after setup (p50 / p95, {} samples) | {:.3} ms / {:.3} ms |",
            self.open.after_setup.samples,
            self.open.after_setup.store_open_ms.p50_ms,
            self.open.after_setup.store_open_ms.p95_ms
        );
        let _ = writeln!(
            out,
            "| Store open after events (p50 / p95, {} samples) | {:.3} ms / {:.3} ms |",
            self.open.after_events.samples,
            self.open.after_events.store_open_ms.p50_ms,
            self.open.after_events.store_open_ms.p95_ms
        );
        let _ = writeln!(out);

        let _ = writeln!(out, "## What is measured");
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "* **Append**: `Storage::post_message` per event, including hybrid signing, the \
             per-record log fsync and the redb index commit."
        );
        let _ = writeln!(
            out,
            "* **Recent reads**: `Storage::history` over the last {} events of every channel, \
             repeated {} times; this includes event signature verification.",
            self.reads.recent_history.window, self.reads.recent_history.rounds
        );
        let _ = writeln!(
            out,
            "* **Guild scan**: `Storage::events_after` in pages of up to {} events ({} byte \
             budget) across every guild, oldest first; this also verifies every event it returns.",
            self.config.scan_page_size, self.config.scan_max_bytes
        );
        let _ = writeln!(
            out,
            "* **Storage**: recursive byte count of the store root, split into event segments \
             under `guilds/`, the meta shard, and per-guild index shards."
        );
        let _ = writeln!(
            out,
            "* **Open**: `Store::open` after setup and after the append run, repeated {} times \
             at each checkpoint. Recovery opens every guild shard and log, so this is the \
             observed open cost at this shape.",
            self.config.open_samples
        );
        let _ = writeln!(out);

        let _ = writeln!(out, "## What this does not prove");
        let _ = writeln!(out);
        for deferred in &self.deferred {
            let _ = writeln!(
                out,
                "* **{}** — {}: {}",
                deferred.name, deferred.status, deferred.reason
            );
        }
        for limit in &self.limits {
            let _ = writeln!(out, "* {limit}");
        }
        out
    }
}

pub fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.2} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.2} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_are_human_readable() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(2_048), "2.00 KiB");
        assert_eq!(human_bytes(3 * 1024 * 1024), "3.00 MiB");
    }
}
