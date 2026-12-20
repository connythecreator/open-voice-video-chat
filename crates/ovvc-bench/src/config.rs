use std::fmt;

use serde::Serialize;

/// Hard upper bounds for one harness run.
///
/// These exist so a mistyped `--events` cannot fill the disk before the
/// projected-size check in [`BenchConfig::validate`] gets a chance to run. The
/// disk budget is the primary guard; these are the secondary one.
pub const MAX_EVENTS: usize = 1_000_000;
pub const MAX_GUILDS: usize = 256;
pub const MAX_CHANNELS: usize = 128;
pub const MAX_MEMBERS: usize = 256;
/// Guild shards and logs are one file per guild, and each guild needs one
/// identity per member. At 256 × 256 that would be 65,536 ML-DSA keypairs in
/// memory; cap the combined shape instead.
pub const MAX_TOTAL_IDENTITIES: usize = 4_096;
pub const MAX_TOTAL_CHANNELS: usize = 4_096;
/// The core message limit is larger, but a capacity run should not turn into
/// an attachment-scale test by accident.
pub const MAX_BODY_BYTES: usize = 4 * 1024;
/// Conservative allocation per event: the hybrid signature envelope carries a
/// 1,952-byte ML-DSA-65 verifying key and a 3,309-byte signature, and indexing
/// adds redb rows. This is deliberately above the observed figure so the
/// pre-flight estimate cannot understate the disk a run needs.
pub const ESTIMATED_BYTES_PER_EVENT: u64 = 8 * 1024;
pub const DEFAULT_DISK_BUDGET_MB: u64 = 2_048;

/// Which default shape a run starts from.
///
/// Every field can still be overridden on the command line; the mode only
/// chooses the starting numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Smoke,
    Full,
}

impl Mode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Smoke => "smoke",
            Self::Full => "full",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Everything a run needs to know before it touches the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchConfig {
    pub mode: Mode,
    /// Guilds (communes) opened in one store.
    pub guilds: usize,
    /// Text channels per guild, including the default `general` channel.
    pub channels: usize,
    /// Member identities per guild that author messages.
    pub members: usize,
    /// Message events appended after setup.
    pub events: usize,
    /// Window of the recent-message read.
    pub read_limit: usize,
    /// Passes over every channel for the recent-message read.
    pub read_rounds: usize,
    /// Page size for the guild-wide ordered scan.
    pub scan_page_size: usize,
    /// Times to reopen the store at each open checkpoint.
    pub open_samples: usize,
    /// Byte budget for one scan page.
    pub scan_max_bytes: usize,
    /// Message body length in bytes.
    pub body_bytes: usize,
    /// Seed for the deterministic identity set.
    pub seed: u64,
    /// Abort if the live store exceeds this size.
    pub disk_budget_mb: u64,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self::smoke()
    }
}

impl BenchConfig {
    /// The two-minute, low-disk shape. The exact runtime depends on the host;
    /// see `benchmarks/README.md`.
    pub const fn smoke() -> Self {
        Self {
            mode: Mode::Smoke,
            guilds: 3,
            channels: 3,
            members: 3,
            events: 2_000,
            read_limit: 50,
            read_rounds: 5,
            scan_page_size: 500,
            open_samples: 3,
            scan_max_bytes: 1024 * 1024,
            body_bytes: 64,
            seed: 0x0f0c_0b3e_4e21_0001,
            disk_budget_mb: DEFAULT_DISK_BUDGET_MB,
        }
    }

    /// A larger shape for a deliberate run. It is still bounded by the disk
    /// budget and the hard caps above; it is not the eventual 25M-member test.
    pub const fn full() -> Self {
        Self {
            mode: Mode::Full,
            guilds: 10,
            channels: 5,
            members: 10,
            events: 50_000,
            read_limit: 100,
            read_rounds: 10,
            scan_page_size: 500,
            open_samples: 5,
            scan_max_bytes: 1024 * 1024,
            body_bytes: 256,
            seed: 0x0f0c_0b3e_4e21_0002,
            disk_budget_mb: DEFAULT_DISK_BUDGET_MB,
        }
    }

    pub const fn disk_budget_bytes(&self) -> u64 {
        self.disk_budget_mb.saturating_mul(1024 * 1024)
    }

    /// Identities needed to run the configured shape: one member per author
    /// per guild.
    pub const fn total_identities(&self) -> usize {
        self.guilds.saturating_mul(self.members)
    }

    pub const fn total_channels(&self) -> usize {
        self.guilds.saturating_mul(self.channels)
    }

    /// Events written before the timed append loop: guild creation writes
    /// three events per guild, every extra channel one, and every non-founder
    /// member one.
    pub const fn setup_events(&self) -> usize {
        self.guilds
            .saturating_mul(3 + self.channels.saturating_sub(1) + self.members.saturating_sub(1))
    }

    pub fn projected_bytes(&self) -> u64 {
        (self.setup_events() as u64 + self.events as u64).saturating_mul(ESTIMATED_BYTES_PER_EVENT)
    }

    /// Reject a shape before it creates anything.
    pub fn validate(&self) -> Result<(), String> {
        if self.guilds == 0 {
            return Err("--guilds must be at least 1".to_string());
        }
        if self.channels == 0 {
            return Err("--channels must be at least 1".to_string());
        }
        if self.members == 0 {
            return Err("--members must be at least 1".to_string());
        }
        if self.events == 0 {
            return Err("--events must be at least 1".to_string());
        }
        if self.read_limit == 0 {
            return Err("--read-limit must be at least 1".to_string());
        }
        if self.read_rounds == 0 {
            return Err("--read-rounds must be at least 1".to_string());
        }
        if self.scan_page_size == 0 {
            return Err("--page-size must be at least 1".to_string());
        }
        if self.open_samples == 0 {
            return Err("--open-samples must be at least 1".to_string());
        }
        if self.scan_max_bytes == 0 {
            return Err("--scan-max-bytes must be at least 1".to_string());
        }
        if self.body_bytes == 0 || self.body_bytes > MAX_BODY_BYTES {
            return Err(format!(
                "--body-bytes must be between 1 and {MAX_BODY_BYTES}"
            ));
        }
        if self.guilds > MAX_GUILDS {
            return Err(format!("--guilds may not exceed {MAX_GUILDS}"));
        }
        if self.channels > MAX_CHANNELS {
            return Err(format!("--channels may not exceed {MAX_CHANNELS}"));
        }
        if self.members > MAX_MEMBERS {
            return Err(format!("--members may not exceed {MAX_MEMBERS}"));
        }
        if self.events > MAX_EVENTS {
            return Err(format!("--events may not exceed {MAX_EVENTS}"));
        }
        if self.total_identities() > MAX_TOTAL_IDENTITIES {
            return Err(format!(
                "--guilds × --members = {} exceeds the {MAX_TOTAL_IDENTITIES}-identity cap",
                self.total_identities()
            ));
        }
        if self.total_channels() > MAX_TOTAL_CHANNELS {
            return Err(format!(
                "--guilds × --channels = {} exceeds the {MAX_TOTAL_CHANNELS}-channel cap",
                self.total_channels()
            ));
        }
        let projected = self.projected_bytes();
        let budget = self.disk_budget_bytes();
        if projected > budget {
            return Err(format!(
                "projected store size {} MiB exceeds --disk-budget-mb {}; lower --events/--guilds or raise the budget deliberately",
                projected / (1024 * 1024),
                self.disk_budget_mb
            ));
        }
        Ok(())
    }

    /// The exact command-line equivalent of this configuration, printed in the
    /// report so a result can be reproduced without reading the JSON.
    pub fn reproduce_args(&self) -> String {
        format!(
            "cargo run --release -p ovvc-bench -- run --mode {} --guilds {} --channels {} --members {} --events {} --read-limit {} --read-rounds {} --page-size {} --open-samples {} --body-bytes {} --seed {} --disk-budget-mb {}",
            self.mode,
            self.guilds,
            self.channels,
            self.members,
            self.events,
            self.read_limit,
            self.read_rounds,
            self.scan_page_size,
            self.open_samples,
            self.body_bytes,
            self.seed,
            self.disk_budget_mb
        )
    }
}

/// The configuration as it appears in the JSON result.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigReport {
    pub mode: &'static str,
    pub guilds: usize,
    pub channels_per_guild: usize,
    pub members_per_guild: usize,
    pub events: usize,
    pub read_limit: usize,
    pub read_rounds: usize,
    pub scan_page_size: usize,
    pub open_samples: usize,
    pub scan_max_bytes: usize,
    pub body_bytes: usize,
    pub seed: u64,
    pub disk_budget_mb: u64,
    pub projected_bytes: u64,
    pub reproduce: String,
}

impl From<&BenchConfig> for ConfigReport {
    fn from(config: &BenchConfig) -> Self {
        Self {
            mode: config.mode.as_str(),
            guilds: config.guilds,
            channels_per_guild: config.channels,
            members_per_guild: config.members,
            events: config.events,
            read_limit: config.read_limit,
            read_rounds: config.read_rounds,
            scan_page_size: config.scan_page_size,
            open_samples: config.open_samples,
            scan_max_bytes: config.scan_max_bytes,
            body_bytes: config.body_bytes,
            seed: config.seed,
            disk_budget_mb: config.disk_budget_mb,
            projected_bytes: config.projected_bytes(),
            reproduce: config.reproduce_args(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke_defaults_are_small_and_valid() {
        let config = BenchConfig::smoke();
        config.validate().unwrap();
        assert_eq!(config.guilds, 3);
        assert_eq!(config.channels, 3);
        assert_eq!(config.events, 2_000);
        assert!(config.projected_bytes() < config.disk_budget_bytes());
    }

    #[test]
    fn the_disk_budget_is_the_first_refusal() {
        let mut config = BenchConfig::smoke();
        config.disk_budget_mb = 1;
        let error = config.validate().unwrap_err();
        assert!(error.contains("projected store size"), "{error}");
    }

    #[test]
    fn the_identity_cap_is_enforced() {
        let mut config = BenchConfig::smoke();
        config.guilds = 256;
        config.members = 256;
        config.disk_budget_mb = 100_000;
        let error = config.validate().unwrap_err();
        assert!(error.contains("identity cap"), "{error}");
    }

    #[test]
    fn setup_event_count_matches_the_creation_path() {
        let config = BenchConfig::smoke();
        // 3 guilds × (3 creation events + 2 extra channels + 2 extra members)
        assert_eq!(config.setup_events(), 3 * 7);
    }

    #[test]
    fn reproduce_args_round_trip_the_shape() {
        let config = BenchConfig::full();
        let args = config.reproduce_args();
        assert!(args.contains("--mode full"));
        assert!(args.contains("--events 50000"));
    }
}
