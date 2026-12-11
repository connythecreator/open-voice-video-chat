//! Errors returned while encoding or reconstructing an erasure-coded batch.

use thiserror::Error;

/// Why [`crate::encode`] refused a batch.
///
/// Encoding never fails after these checks: the parameters are validated
/// before any Reed-Solomon work starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum EncodeError {
    /// `k` was zero. A batch needs at least one data shard.
    #[error("k must be at least 1")]
    KZero,

    /// `n` was smaller than `k`, so the code could not tolerate any loss.
    #[error("n ({n}) must be at least k ({k})")]
    NLessThanK {
        /// Requested total shard count.
        n: usize,
        /// Requested data shard count.
        k: usize,
    },

    /// `n` was larger than the crate's shard budget.
    #[error("n ({n}) exceeds the maximum of {max}")]
    NTooLarge {
        /// Requested total shard count.
        n: usize,
        /// Largest accepted total shard count.
        max: usize,
    },

    /// The input was larger than the crate's batch budget.
    #[error("input size {size} exceeds the maximum of {max} bytes")]
    InputTooLarge {
        /// Requested input size in bytes.
        size: u64,
        /// Largest accepted input size in bytes.
        max: u64,
    },
}

/// Why [`crate::reconstruct`] could not rebuild a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ReconstructError {
    /// Fewer than `k` shards survived. The caller offered no corrupt shard
    /// that could explain the shortfall.
    #[error("too few shards: have {have}, need {need}")]
    TooFewShards {
        /// Valid shards that were present.
        have: usize,
        /// Data shards required by the manifest.
        need: usize,
    },

    /// At least one shard failed its hash check and the remaining valid shards
    /// were not enough to rebuild the batch.
    ///
    /// A corrupt shard is *ignored* when `k` valid shards remain; this error is
    /// only returned when it cannot be ignored. `index` is the lowest-numbered
    /// corrupt shard, not every one.
    #[error("corrupt shard {index}: only {have} valid shards, need {need}")]
    CorruptShard {
        /// Index of the lowest corrupt shard.
        index: usize,
        /// Valid shards that were present.
        have: usize,
        /// Data shards required by the manifest.
        need: usize,
    },

    /// The manifest is internally inconsistent, or the shards do not belong to
    /// it: bad bounds, a shard list of the wrong length, a shard in the wrong
    /// slot, or a Merkle root that does not cover the hash list.
    ///
    /// `detail` is a stable, human-readable reason; matching on the variant is
    /// the supported way to branch on it.
    #[error("manifest mismatch: {detail}")]
    ManifestMismatch {
        /// Why the manifest and shards do not agree.
        detail: &'static str,
    },
}
