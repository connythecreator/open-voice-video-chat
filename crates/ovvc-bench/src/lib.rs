//! A small, reproducible capacity benchmark harness for the ovvc store.
//!
//! This crate measures the storage and event-model behaviour that exists in
//! this tree. It does not model Discord's member caps, star calls, erasure
//! coding or garbage collection, and it must not be read as a claim about
//! them. The measurements it does take are described in `benchmarks/README.md`
//! at the repository root.
//!
//! The harness is intentionally a plain library plus a binary rather than a
//! criterion suite: every number here is a wall-clock observation of the real
//! [`ovvc_store::Store`], and criterion would add a dependency without
//! changing what is measured.
//!
//! ```
//! use ovvc_bench::{BenchConfig, RunOptions, run_capacity};
//!
//! let dir = tempfile::tempdir().unwrap();
//! let mut config = BenchConfig::smoke();
//! config.guilds = 1;
//! config.channels = 1;
//! config.members = 1;
//! config.events = 8;
//! let report = run_capacity(
//!     &config,
//!     &RunOptions {
//!         data_dir: Some(dir.path().join("data")),
//!         keep_data: false,
//!     },
//! )
//! .unwrap();
//! assert_eq!(report.append.events, 8);
//! ```

pub mod capacity;
pub mod config;
pub mod report;
pub mod stats;
pub mod sync_probe;
pub mod system;

pub use capacity::{RunOptions, run_capacity, write_results};
pub use config::{BenchConfig, Mode};
pub use report::BenchReport;
pub use sync_probe::{DEFERRED_SYNC_REASON, SyncProbePlan};
