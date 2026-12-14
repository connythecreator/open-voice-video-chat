use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};
use ovvc_bench::config::BenchConfig;
use ovvc_bench::report::human_bytes;
use ovvc_bench::sync_probe::SyncProbePlan;
use ovvc_bench::{Mode, RunOptions, run_capacity, write_results};

#[derive(Parser)]
#[command(
    name = "ovvc-bench",
    version,
    about = "Reproducible capacity benchmark harness for the ovvc store",
    long_about = "Measures the event append path, recent-message reads, ordered guild scan, \
                  on-disk size and shard open cost of the real ovvc-store. It does not model \
                  star calls, erasure coding, garbage collection or Discord-scale member caps."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Run the capacity benchmark and write JSON plus Markdown results.
    Run(Box<RunArgs>),
    /// Report the status of the two-daemon convergence slice (deferred).
    SyncConvergence,
}

#[derive(Clone, Args)]
struct RunArgs {
    /// Starting shape: smoke is under two minutes by design, full is larger.
    #[arg(long, value_enum, default_value_t = ModeArg::Smoke)]
    mode: ModeArg,
    /// Guilds (communes) in the store.
    #[arg(long)]
    guilds: Option<usize>,
    /// Text channels per guild, including the default general channel.
    #[arg(long)]
    channels: Option<usize>,
    /// Member identities per guild that author messages.
    #[arg(long)]
    members: Option<usize>,
    /// Message events appended after setup.
    #[arg(long)]
    events: Option<usize>,
    /// Window of the recent-message read.
    #[arg(long)]
    read_limit: Option<usize>,
    /// Passes over every channel for the recent-message read.
    #[arg(long)]
    read_rounds: Option<usize>,
    /// Page size for the ordered guild scan.
    #[arg(long)]
    page_size: Option<usize>,
    /// Times to reopen the store at each open checkpoint.
    #[arg(long)]
    open_samples: Option<usize>,
    /// Message body length in bytes.
    #[arg(long)]
    body_bytes: Option<usize>,
    /// Seed for the deterministic identity set.
    #[arg(long)]
    seed: Option<u64>,
    /// Hard cap on the live store; the run aborts if it is exceeded.
    #[arg(long)]
    disk_budget_mb: Option<u64>,
    /// Where to write results. Defaults to benchmarks/results.
    #[arg(long)]
    output_dir: Option<PathBuf>,
    /// Parent directory for the throwaway store. Defaults to the OS temp dir.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Do not delete the throwaway store (prints its path).
    #[arg(long)]
    keep_data: bool,
    /// Measure and print but do not write JSON or Markdown.
    #[arg(long)]
    no_write: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Smoke,
    Full,
}

impl RunArgs {
    fn config(&self) -> BenchConfig {
        let mut config = match self.mode {
            ModeArg::Smoke => BenchConfig::smoke(),
            ModeArg::Full => BenchConfig::full(),
        };
        if let Some(value) = self.guilds {
            config.guilds = value;
        }
        if let Some(value) = self.channels {
            config.channels = value;
        }
        if let Some(value) = self.members {
            config.members = value;
        }
        if let Some(value) = self.events {
            config.events = value;
        }
        if let Some(value) = self.read_limit {
            config.read_limit = value;
        }
        if let Some(value) = self.read_rounds {
            config.read_rounds = value;
        }
        if let Some(value) = self.page_size {
            config.scan_page_size = value;
        }
        if let Some(value) = self.open_samples {
            config.open_samples = value;
        }
        if let Some(value) = self.body_bytes {
            config.body_bytes = value;
        }
        if let Some(value) = self.seed {
            config.seed = value;
        }
        if let Some(value) = self.disk_budget_mb {
            config.disk_budget_mb = value;
        }
        config.mode = match self.mode {
            ModeArg::Smoke => Mode::Smoke,
            ModeArg::Full => Mode::Full,
        };
        config
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::SyncConvergence) => {
            let plan = SyncProbePlan::deferred();
            println!("{}", serde_json::to_string_pretty(&plan)?);
            eprintln!(
                "sync-convergence is deferred; no convergence number was produced. \
                 See benchmarks/README.md."
            );
            std::process::exit(2);
        }
        Some(Command::Run(args)) => run(&args),
        None => run(&cli.run),
    }
}

fn run(args: &RunArgs) -> Result<()> {
    let config = args.config();
    let report = run_capacity(
        &config,
        &RunOptions {
            data_dir: args.data_dir.clone(),
            keep_data: args.keep_data,
        },
    )?;

    if args.no_write {
        println!("{}", report.to_markdown());
    } else {
        let dir = write_results(&report, args.output_dir.as_deref())?;
        println!("wrote {}", dir.join("result.json").display());
        println!("wrote {}", dir.join("summary.md").display());
    }

    println!();
    println!(
        "mode={} guilds={} channels/guild={} members/guild={} events={}",
        config.mode, config.guilds, config.channels, config.members, config.events
    );
    println!(
        "append: {:.0} events/s, p50 {:.3} ms, p95 {:.3} ms",
        report.append.events_per_second,
        report.append.latency_ms.p50_ms,
        report.append.latency_ms.p95_ms
    );
    println!(
        "recent reads: {:.0} reads/s, p50 {:.3} ms, p95 {:.3} ms",
        report.reads.recent_history.reads_per_second,
        report.reads.recent_history.latency_ms.p50_ms,
        report.reads.recent_history.latency_ms.p95_ms
    );
    println!(
        "guild scan: {:.0} events/s over {} events",
        report.reads.guild_scan.events_per_second, report.reads.guild_scan.events
    );
    println!(
        "storage: {} total ({}), {:.0} B/appended event, {:.0} B/event log",
        human_bytes(report.storage.after_events.total_bytes),
        report.storage.after_events.total_bytes,
        report.storage.incremental_bytes_per_event,
        report.storage.log_bytes_per_event
    );
    println!(
        "open: p50 {:.3} ms after setup, p50 {:.3} ms after events; {} guild shards",
        report.open.after_setup.store_open_ms.p50_ms,
        report.open.after_events.store_open_ms.p50_ms,
        report.storage.after_events.guild_shard_files
    );
    Ok(())
}
