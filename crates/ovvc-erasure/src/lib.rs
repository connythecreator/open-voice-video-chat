//! Reed-Solomon erasure coding and shard manifests for ovvc history batches.
//!
//! Phase 4.2 splits an old event batch into `n` shards and keeps only some of
//! them on each member. Any `k` shards rebuild the batch; losing up to `n - k`
//! shards is tolerated. This crate is the standalone coding layer for that
//! design: it turns bytes into shards, commits the shard set to a
//! [`ShardManifest`], and reconstructs the bytes while rejecting corrupt
//! shards.
//!
//! It deliberately does **not** assign shards to members, sign the manifest,
//! store shards, or talk to the network. Those belong to the store and shard
//! assignment lanes. The manifest is meant to be committed as a signed event;
//! before that happens it is only a self-consistent container, not an
//! authenticated one.
//!
//! # Layout
//!
//! The input is masked with a deterministic per-batch keystream, then split
//! into `k` equal shards of `ceil(total_bytes / k)` bytes; the last shard is
//! zero-padded. The mask is derived from the guild and batch, so the same
//! plaintext under a different batch produces different shards. The remaining
//! `n - k` shards are parity from `reed-solomon-erasure` (GF(256)).
//! `total_bytes` records the original length, so reconstruction unmasks and
//! truncates the padding. `k == n` is allowed and means "no parity": every
//! shard is a data shard and all of them are needed.
//!
//! Empty input is a special case: there is no parity to compute, every shard
//! is empty, and reconstruction returns an empty buffer as soon as `k` valid
//! shards are present.
//!
//! # Shard hashes
//!
//! A shard hash is BLAKE3 over a fixed context frame followed by the shard
//! bytes:
//!
//! ```text
//! "ovvc-erasure/shard/v1" | guild_id (32) | batch_id (u64 LE)
//!   | k (u8) | n (u8) | total_bytes (u64 LE) | index (u8) | bytes
//! ```
//!
//! Binding the batch identity and index means a shard copied from another
//! batch, or stored under the wrong index, cannot be passed off as a member of
//! this one: the per-batch mask already made the shard bytes different, and
//! the hash frame commits to the batch and index as well.
//! [`ShardManifest::verify_shard`] exposes the check. A shard that fails it is
//! treated as *missing* by [`reconstruct`], never as a reason to discard the
//! other shards.
//!
//! # Merkle root
//!
//! `merkle_root` commits to the whole ordered set of shard hashes:
//!
//! * leaf: `BLAKE3(0x00 || shard_hash)`
//! * node: `BLAKE3(0x01 || left || right)`
//! * an odd node at the end of a level is carried up unchanged
//! * a single hash is the leaf hash; an empty list is the all-zero root
//!
//! [`merkle_root`] computes it and [`ShardManifest::merkle_root_matches`]
//! checks it. A manifest whose hash list and root disagree is refused outright.
//!
//! # Limits and determinism
//!
//! * `k >= 1`, `n >= k`, `n <= 64` ([`MAX_SHARDS`]).
//! * Input at most 16 MiB ([`MAX_TOTAL_BYTES`]). Larger content is split into
//!   several batches; the limit bounds the `n / k` encoded working set.
//! * Encoding is deterministic: the same bytes, parameters and identity
//!   produce byte-identical shards, hashes and manifest.

#![forbid(unsafe_code)]

mod error;

use reed_solomon_erasure::galois_8::ReedSolomon;

pub use error::{EncodeError, ReconstructError};

/// Largest accepted total shard count.
pub const MAX_SHARDS: usize = 64;

/// Largest accepted input size for one batch, in bytes (16 MiB).
///
/// A batch is encoded in memory as `n / k` copies of the input, so this keeps
/// the worst case bounded. Content larger than this belongs in several batches.
pub const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024;

/// Length of one shard hash (BLAKE3-256).
pub const HASH_BYTES: usize = 32;

const SHARD_DOMAIN: &[u8] = b"ovvc-erasure/shard/v1";
const BATCH_MASK_DOMAIN: &[u8] = b"ovvc-erasure/batch-mask/v1";
const LEAF_DOMAIN: u8 = 0x00;
const NODE_DOMAIN: u8 = 0x01;

/// The deterministic per-batch mask XORed over the input before coding.
///
/// Binding the mask to the guild and batch makes the coded shards themselves
/// differ between batches, so a shard copied from another batch cannot match
/// this manifest even when the plaintext is identical.
fn batch_mask(guild_id: &[u8; HASH_BYTES], batch_id: u64, len: usize) -> Vec<u8> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(BATCH_MASK_DOMAIN);
    hasher.update(guild_id);
    hasher.update(&batch_id.to_le_bytes());
    let mut mask = vec![0u8; len];
    if len > 0 {
        hasher.finalize_xof().fill(&mut mask);
    }
    mask
}

fn apply_mask(bytes: &[u8], guild_id: &[u8; HASH_BYTES], batch_id: u64) -> Vec<u8> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let mask = batch_mask(guild_id, batch_id, bytes.len());
    bytes
        .iter()
        .zip(mask)
        .map(|(byte, mask)| byte ^ mask)
        .collect()
}

/// The commitment a batch's shards hang off.
///
/// `shard_hashes[i]` is the [`Shard`] hash of index `i`, in order, and
/// `merkle_root` is the Merkle root over that list. `total_bytes` is the
/// original length, not the padded length.
///
/// The manifest does not carry a signature. Phase 4.2 commits it as a signed
/// event; until then it only proves internal consistency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardManifest {
    /// Raw 32-byte guild id this batch belongs to
    /// (`GuildId::as_bytes()` in `ovvc-core`).
    pub guild_id: [u8; HASH_BYTES],
    /// Monotonic batch number within the guild.
    pub batch_id: u64,
    /// Number of data shards, `1..=n`.
    pub k: u8,
    /// Total shards, `k..=MAX_SHARDS`.
    pub n: u8,
    /// Original (unpadded) input length.
    pub total_bytes: u64,
    /// One hash per shard, in index order.
    pub shard_hashes: Vec<[u8; HASH_BYTES]>,
    /// Merkle root over `shard_hashes`.
    pub merkle_root: [u8; HASH_BYTES],
}

impl ShardManifest {
    /// Whether `shard` is the genuine member of this manifest at its index.
    ///
    /// Returns `false` for an index outside `0..n` and for any byte change.
    /// This is the check [`reconstruct`] applies before using a shard.
    pub fn verify_shard(&self, shard: &Shard) -> bool {
        let index = shard.index as usize;
        if index >= self.n as usize {
            return false;
        }
        match self.shard_hashes.get(index) {
            Some(expected) => *expected == self.shard_hash(index, &shard.bytes),
            None => false,
        }
    }

    /// Whether `merkle_root` is the root of `shard_hashes`.
    pub fn merkle_root_matches(&self) -> bool {
        self.merkle_root == merkle_root(&self.shard_hashes)
    }

    /// Hash one shard against this manifest's identity and parameters.
    fn shard_hash(&self, index: usize, bytes: &[u8]) -> [u8; HASH_BYTES] {
        debug_assert!(index <= u8::MAX as usize);
        let mut hasher = blake3::Hasher::new();
        hasher.update(SHARD_DOMAIN);
        hasher.update(&self.guild_id);
        hasher.update(&self.batch_id.to_le_bytes());
        hasher.update(&[self.k, self.n]);
        hasher.update(&self.total_bytes.to_le_bytes());
        hasher.update(&[index as u8]);
        hasher.update(bytes);
        *hasher.finalize().as_bytes()
    }
}

/// One coded piece of a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shard {
    /// Position in `0..n`; must match the slot it is passed in.
    pub index: u8,
    /// Shard bytes, `ceil(total_bytes / k)` long (zero-padded for data).
    pub bytes: Vec<u8>,
}

/// Compute the Merkle root over a list of shard hashes.
///
/// See the crate docs for the exact construction. The empty list hashes to the
/// all-zero root; a real manifest always has at least one shard.
pub fn merkle_root(shard_hashes: &[[u8; HASH_BYTES]]) -> [u8; HASH_BYTES] {
    if shard_hashes.is_empty() {
        return [0u8; HASH_BYTES];
    }

    let mut level: Vec<[u8; HASH_BYTES]> = shard_hashes.iter().map(hash_leaf).collect();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            match pair {
                [left, right] => next.push(hash_node(left, right)),
                [only] => next.push(*only),
                _ => unreachable!("chunks(2) yields one or two items"),
            }
        }
        level = next;
    }
    level[0]
}

fn hash_leaf(shard_hash: &[u8; HASH_BYTES]) -> [u8; HASH_BYTES] {
    let mut framed = [0u8; 1 + HASH_BYTES];
    framed[0] = LEAF_DOMAIN;
    framed[1..].copy_from_slice(shard_hash);
    *blake3::hash(&framed).as_bytes()
}

fn hash_node(left: &[u8; HASH_BYTES], right: &[u8; HASH_BYTES]) -> [u8; HASH_BYTES] {
    let mut framed = [0u8; 1 + 2 * HASH_BYTES];
    framed[0] = NODE_DOMAIN;
    framed[1..1 + HASH_BYTES].copy_from_slice(left);
    framed[1 + HASH_BYTES..].copy_from_slice(right);
    *blake3::hash(&framed).as_bytes()
}

/// Split `bytes` into `n` shards of which any `k` reconstruct it.
///
/// `guild_id` and `batch_id` are bound into every shard hash and copied into
/// the returned manifest. The output is deterministic for the same inputs.
///
/// # Errors
///
/// Returns [`EncodeError`] for `k == 0`, `n < k`, `n > MAX_SHARDS`, or input
/// over [`MAX_TOTAL_BYTES`].
pub fn encode(
    bytes: &[u8],
    k: usize,
    n: usize,
    guild_id: [u8; HASH_BYTES],
    batch_id: u64,
) -> Result<(ShardManifest, Vec<Shard>), EncodeError> {
    validate_params(bytes.len(), k, n)?;

    let masked = apply_mask(bytes, &guild_id, batch_id);
    let total_bytes = masked.len() as u64;
    let chunk_size = if masked.is_empty() {
        0
    } else {
        masked.len().div_ceil(k)
    };

    let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(n);
    for index in 0..k {
        let start = index * chunk_size;
        let end = (start + chunk_size).min(masked.len());
        let mut shard = vec![0u8; chunk_size];
        if start < masked.len() {
            shard[..end - start].copy_from_slice(&masked[start..end]);
        }
        buffers.push(shard);
    }
    // Parity shards start zeroed and are overwritten by the encoder. Empty
    // input needs no Reed-Solomon pass: zero-length shards are rejected by the
    // backend and carry no information anyway.
    buffers.resize(n, vec![0u8; chunk_size]);
    if n > k && chunk_size > 0 {
        let rs = ReedSolomon::new(k, n - k).expect("validated k >= 1, n > k, and n <= MAX_SHARDS");
        rs.encode(buffers.as_mut_slice())
            .expect("all shards are the same non-zero length");
    }

    let mut manifest = ShardManifest {
        guild_id,
        batch_id,
        k: k as u8,
        n: n as u8,
        total_bytes,
        shard_hashes: Vec::with_capacity(n),
        merkle_root: [0u8; HASH_BYTES],
    };
    let shard_hashes: Vec<[u8; HASH_BYTES]> = buffers
        .iter()
        .enumerate()
        .map(|(index, shard)| manifest.shard_hash(index, shard))
        .collect();
    manifest.merkle_root = merkle_root(&shard_hashes);
    manifest.shard_hashes = shard_hashes;

    let shards = buffers
        .into_iter()
        .enumerate()
        .map(|(index, bytes)| Shard {
            index: index as u8,
            bytes,
        })
        .collect();

    Ok((manifest, shards))
}

/// Rebuild the original bytes from at least `k` valid shards.
///
/// `shards` must have exactly `n` slots. `None` means "not available"; a shard
/// that is present but whose hash does not match the manifest is treated the
/// same as `None`. A shard in the wrong slot (its `index` does not equal its
/// position) or a shard list of the wrong length is a manifest mismatch and is
/// refused outright.
///
/// # Errors
///
/// * [`ReconstructError::TooFewShards`] when fewer than `k` valid shards are
///   present and none was rejected as corrupt.
/// * [`ReconstructError::CorruptShard`] when the shortfall is caused by a
///   shard that failed its hash check.
/// * [`ReconstructError::ManifestMismatch`] for a malformed manifest, a
///   wrong-length shard list, or a shard in the wrong slot.
pub fn reconstruct(
    manifest: &ShardManifest,
    shards: &[Option<Shard>],
) -> Result<Vec<u8>, ReconstructError> {
    let k = manifest.k as usize;
    let n = manifest.n as usize;
    let chunk_size = validate_manifest(manifest)?;

    if shards.len() != n {
        return Err(ReconstructError::ManifestMismatch {
            detail: "shard list length does not match n",
        });
    }

    let mut present: Vec<Option<Vec<u8>>> = vec![None; n];
    let mut corrupt: Option<usize> = None;

    for (slot, entry) in shards.iter().enumerate() {
        let Some(shard) = entry else {
            continue;
        };
        if shard.index as usize != slot {
            return Err(ReconstructError::ManifestMismatch {
                detail: "shard index does not match its slot",
            });
        }
        if shard.bytes.len() != chunk_size
            || manifest.shard_hashes[slot] != manifest.shard_hash(slot, &shard.bytes)
        {
            corrupt.get_or_insert(slot);
            continue;
        }
        present[slot] = Some(shard.bytes.clone());
    }

    let have = present.iter().filter(|slot| slot.is_some()).count();
    if have < k {
        return Err(match corrupt {
            Some(index) => ReconstructError::CorruptShard {
                index,
                have,
                need: k,
            },
            None => ReconstructError::TooFewShards { have, need: k },
        });
    }

    // Every empty-input shard hashes the same context frame with no bytes, so
    // the check above still applies; there is simply nothing to rebuild.
    if manifest.total_bytes == 0 {
        return Ok(Vec::new());
    }

    let data: Vec<Vec<u8>> = if n > k {
        let mut slots = present;
        let rs = ReedSolomon::new(k, n - k).map_err(|_| ReconstructError::ManifestMismatch {
            detail: "invalid erasure parameters",
        })?;
        rs.reconstruct(slots.as_mut_slice())
            .map_err(|_| ReconstructError::ManifestMismatch {
                detail: "reed-solomon reconstruction failed",
            })?;
        slots
            .into_iter()
            .take(k)
            .map(|slot| {
                slot.ok_or(ReconstructError::ManifestMismatch {
                    detail: "reconstruction left a data shard missing",
                })
            })
            .collect::<Result<_, _>>()?
    } else {
        // n == k: no parity, so at least k valid slots means every slot.
        present
            .into_iter()
            .take(k)
            .map(|slot| {
                slot.ok_or(ReconstructError::ManifestMismatch {
                    detail: "reconstruction left a data shard missing",
                })
            })
            .collect::<Result<_, _>>()?
    };

    let mut out = Vec::with_capacity(manifest.total_bytes as usize);
    for shard in data {
        out.extend_from_slice(&shard);
    }
    if out.len() < manifest.total_bytes as usize {
        return Err(ReconstructError::ManifestMismatch {
            detail: "total_bytes exceeds the reconstructed shards",
        });
    }
    out.truncate(manifest.total_bytes as usize);
    Ok(apply_mask(&out, &manifest.guild_id, manifest.batch_id))
}

fn validate_params(len: usize, k: usize, n: usize) -> Result<(), EncodeError> {
    if k == 0 {
        return Err(EncodeError::KZero);
    }
    if n < k {
        return Err(EncodeError::NLessThanK { n, k });
    }
    if n > MAX_SHARDS {
        return Err(EncodeError::NTooLarge { n, max: MAX_SHARDS });
    }
    if len as u64 > MAX_TOTAL_BYTES {
        return Err(EncodeError::InputTooLarge {
            size: len as u64,
            max: MAX_TOTAL_BYTES,
        });
    }
    Ok(())
}

/// Validate a manifest and return the expected shard length.
fn validate_manifest(manifest: &ShardManifest) -> Result<usize, ReconstructError> {
    if manifest.k == 0 {
        return Err(ReconstructError::ManifestMismatch {
            detail: "k must be at least 1",
        });
    }
    if manifest.n < manifest.k {
        return Err(ReconstructError::ManifestMismatch {
            detail: "n must be at least k",
        });
    }
    if manifest.n as usize > MAX_SHARDS {
        return Err(ReconstructError::ManifestMismatch {
            detail: "n exceeds the maximum shard count",
        });
    }
    if manifest.total_bytes > MAX_TOTAL_BYTES {
        return Err(ReconstructError::ManifestMismatch {
            detail: "total_bytes exceeds the maximum batch size",
        });
    }
    if manifest.shard_hashes.len() != manifest.n as usize {
        return Err(ReconstructError::ManifestMismatch {
            detail: "shard_hashes length does not match n",
        });
    }
    if !manifest.merkle_root_matches() {
        return Err(ReconstructError::ManifestMismatch {
            detail: "merkle_root does not match shard_hashes",
        });
    }

    let k = manifest.k as usize;
    Ok(if manifest.total_bytes == 0 {
        0
    } else {
        (manifest.total_bytes as usize).div_ceil(k)
    })
}
