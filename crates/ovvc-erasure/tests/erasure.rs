//! Integration tests for the erasure-coding foundation.

use std::time::Instant;

use ovvc_erasure::{
    EncodeError, MAX_SHARDS, MAX_TOTAL_BYTES, ReconstructError, Shard, ShardManifest, encode,
    merkle_root, reconstruct,
};

const GUILD: [u8; 32] = [0x11; 32];
const BATCH: u64 = 7;

fn encode_ok(bytes: &[u8], k: usize, n: usize) -> (ShardManifest, Vec<Shard>) {
    encode(bytes, k, n, GUILD, BATCH).expect("encode should succeed")
}

fn slots(shards: &[Shard]) -> Vec<Option<Shard>> {
    shards.iter().cloned().map(Some).collect()
}

fn keep(shards: &[Shard], kept: &[usize]) -> Vec<Option<Shard>> {
    shards
        .iter()
        .enumerate()
        .map(|(index, shard)| {
            if kept.contains(&index) {
                Some(shard.clone())
            } else {
                None
            }
        })
        .collect()
}

fn combinations(n: usize, k: usize) -> Vec<Vec<usize>> {
    fn walk(start: usize, n: usize, k: usize, current: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if current.len() == k {
            out.push(current.clone());
            return;
        }
        let remaining = k - current.len();
        for index in start..=n - remaining {
            current.push(index);
            walk(index + 1, n, k, current, out);
            current.pop();
        }
    }

    let mut out = Vec::new();
    walk(0, n, k, &mut Vec::with_capacity(k), &mut out);
    out
}

fn assert_round_trip(bytes: &[u8], k: usize, n: usize) {
    let (manifest, shards) = encode_ok(bytes, k, n);

    assert_eq!(manifest.k as usize, k);
    assert_eq!(manifest.n as usize, n);
    assert_eq!(manifest.total_bytes, bytes.len() as u64);
    assert_eq!(manifest.shard_hashes.len(), n);
    assert_eq!(manifest.merkle_root, merkle_root(&manifest.shard_hashes));
    assert!(manifest.merkle_root_matches());

    assert_eq!(shards.len(), n);
    for (index, shard) in shards.iter().enumerate() {
        assert_eq!(shard.index as usize, index);
        assert!(manifest.verify_shard(shard));
    }

    let rebuilt = reconstruct(&manifest, &slots(&shards)).expect("all shards rebuild");
    assert_eq!(rebuilt.as_slice(), bytes);
}

#[test]
fn round_trip_empty_input() {
    for (k, n) in [(1, 1), (3, 5)] {
        assert_round_trip(&[], k, n);
        let (manifest, shards) = encode_ok(&[], k, n);
        assert_eq!(manifest.total_bytes, 0);
        assert!(shards.iter().all(|shard| shard.bytes.is_empty()));
        // Any k of the empty shards also rebuilds an empty buffer.
        let rebuilt = reconstruct(&manifest, &keep(&shards, &(0..k).collect::<Vec<_>>()))
            .expect("k empty shards rebuild");
        assert!(rebuilt.is_empty());
    }
}

#[test]
fn round_trip_single_byte() {
    assert_round_trip(b"Z", 1, 1);
    assert_round_trip(b"Z", 3, 5);
}

#[test]
fn round_trip_exactly_one_shard() {
    // k = 1 means the whole batch is one data shard plus parity.
    assert_round_trip(&vec![0x5a; 4096], 1, 3);
    // A k-byte input fills exactly one byte of each data shard.
    assert_round_trip(&[1, 2, 3, 4], 4, 7);
}

#[test]
fn round_trip_not_multiple_of_k() {
    let ten: Vec<u8> = (0..10).map(|i| i as u8).collect();
    assert_round_trip(&ten, 3, 5);

    let thousand_one: Vec<u8> = (0..1001).map(|i| (i % 251) as u8).collect();
    assert_round_trip(&thousand_one, 8, 12);
}

#[test]
fn round_trip_one_mib() {
    let bytes = vec![0xa5u8; 1024 * 1024];
    assert_round_trip(&bytes, 4, 7);
}

#[test]
fn any_k_of_n_reconstructs() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (k, n) = (4, 7);
    let (manifest, shards) = encode_ok(&bytes, k, n);

    let subsets = combinations(n, k);
    assert_eq!(subsets.len(), 35);
    for kept in subsets {
        let rebuilt = reconstruct(&manifest, &keep(&shards, &kept))
            .unwrap_or_else(|error| panic!("subset {kept:?} failed: {error}"));
        assert_eq!(rebuilt.as_slice(), bytes.as_slice());
    }

    // With k = 1 every single shard, data or parity, is enough.
    let (manifest, shards) = encode_ok(&bytes[..37], 1, 5);
    for index in 0..5 {
        let rebuilt = reconstruct(&manifest, &keep(&shards, &[index])).expect("one shard rebuilds");
        assert_eq!(rebuilt.as_slice(), &bytes[..37]);
    }
}

#[test]
fn n_equals_k_needs_every_shard() {
    let bytes: Vec<u8> = (0..300).map(|i| i as u8).collect();
    let (manifest, shards) = encode_ok(&bytes, 3, 3);
    assert_eq!(reconstruct(&manifest, &slots(&shards)).unwrap(), bytes);

    let error = reconstruct(&manifest, &keep(&shards, &[0, 1])).unwrap_err();
    assert_eq!(error, ReconstructError::TooFewShards { have: 2, need: 3 });
}

#[test]
fn losing_more_than_n_minus_k_fails() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (manifest, shards) = encode_ok(&bytes, 4, 7);

    // n - k = 3 losses are fine; covered by `any_k_of_n_reconstructs`.
    let error = reconstruct(&manifest, &keep(&shards, &[0, 1, 2])).unwrap_err();
    assert_eq!(error, ReconstructError::TooFewShards { have: 3, need: 4 });

    let error = reconstruct(&manifest, &keep(&shards, &[5, 6])).unwrap_err();
    assert_eq!(error, ReconstructError::TooFewShards { have: 2, need: 4 });
}

#[test]
fn corrupt_shard_ignored_when_enough_remain() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (manifest, shards) = encode_ok(&bytes, 4, 7);

    let mut corrupted = shards.clone();
    corrupted[2].bytes[0] ^= 0xff;

    let rebuilt = reconstruct(&manifest, &slots(&corrupted)).expect("6 good shards rebuild");
    assert_eq!(rebuilt.as_slice(), bytes.as_slice());

    // The corrupt version really is rejected by the per-shard check.
    assert!(!manifest.verify_shard(&corrupted[2]));
    assert!(manifest.verify_shard(&shards[2]));
}

#[test]
fn corrupt_shard_reported_when_not_enough_remain() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (manifest, shards) = encode_ok(&bytes, 4, 7);

    let mut corrupted = shards.clone();
    corrupted[2].bytes[0] ^= 0xff;

    // Exactly k slots offered, one of them corrupt: 3 good, need 4.
    let error = reconstruct(&manifest, &keep(&corrupted, &[0, 1, 2, 3])).unwrap_err();
    assert_eq!(
        error,
        ReconstructError::CorruptShard {
            index: 2,
            have: 3,
            need: 4,
        }
    );

    // Four corrupt shards while all slots are present: the lowest is named.
    let mut many = shards.clone();
    for index in [1, 3, 5, 6] {
        many[index].bytes[0] ^= 0x01;
    }
    let error = reconstruct(&manifest, &slots(&many)).unwrap_err();
    assert_eq!(
        error,
        ReconstructError::CorruptShard {
            index: 1,
            have: 3,
            need: 4,
        }
    );
}

#[test]
fn wrong_index_refused() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (manifest, shards) = encode_ok(&bytes, 4, 7);

    let mut wrong_slot = slots(&shards);
    wrong_slot[1] = Some(Shard {
        index: 0,
        bytes: shards[1].bytes.clone(),
    });

    assert_eq!(
        reconstruct(&manifest, &wrong_slot).unwrap_err(),
        ReconstructError::ManifestMismatch {
            detail: "shard index does not match its slot",
        }
    );
}

#[test]
fn wrong_batch_refused() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (manifest, _) = encode_ok(&bytes, 4, 7);
    let (_, other_batch) = encode(&bytes, 4, 7, GUILD, BATCH + 1).expect("second batch");

    // Same content, different batch id: every shard hash is bound to the
    // batch, so none of them belongs to the first manifest.
    assert_eq!(
        reconstruct(&manifest, &slots(&other_batch)).unwrap_err(),
        ReconstructError::CorruptShard {
            index: 0,
            have: 0,
            need: 4,
        }
    );
}

#[test]
fn wrong_manifest_hash_refused() {
    let bytes: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let (manifest, shards) = encode_ok(&bytes, 4, 7);

    let mut tampered_hash = manifest.clone();
    tampered_hash.shard_hashes[0][0] ^= 0x01;
    assert_eq!(
        reconstruct(&tampered_hash, &slots(&shards)).unwrap_err(),
        ReconstructError::ManifestMismatch {
            detail: "merkle_root does not match shard_hashes",
        }
    );

    let mut tampered_root = manifest.clone();
    tampered_root.merkle_root[0] ^= 0x01;
    assert_eq!(
        reconstruct(&tampered_root, &slots(&shards)).unwrap_err(),
        ReconstructError::ManifestMismatch {
            detail: "merkle_root does not match shard_hashes",
        }
    );

    let mut short_hash_list = manifest.clone();
    short_hash_list.shard_hashes.pop();
    assert_eq!(
        reconstruct(&short_hash_list, &slots(&shards)).unwrap_err(),
        ReconstructError::ManifestMismatch {
            detail: "shard_hashes length does not match n",
        }
    );

    let short_slots: Vec<Option<Shard>> = slots(&shards).into_iter().take(6).collect();
    assert_eq!(
        reconstruct(&manifest, &short_slots).unwrap_err(),
        ReconstructError::ManifestMismatch {
            detail: "shard list length does not match n",
        }
    );
}

#[test]
fn determinism() {
    let bytes: Vec<u8> = (0..1234).map(|i| (i % 253) as u8).collect();

    let first = encode(&bytes, 4, 7, GUILD, BATCH).expect("encode");
    let second = encode(&bytes, 4, 7, GUILD, BATCH).expect("encode");
    assert_eq!(first.0, second.0, "manifests differ between encodes");
    assert_eq!(first.1, second.1, "shards differ between encodes");

    let other = encode(&bytes, 4, 7, GUILD, BATCH + 1).expect("encode");
    assert_ne!(first.0, other.0);
    assert_ne!(first.1, other.1);
}

#[test]
fn bounds_errors_are_distinct() {
    assert_eq!(
        encode(b"x", 0, 4, GUILD, BATCH).unwrap_err(),
        EncodeError::KZero
    );
    assert_eq!(
        encode(b"x", 4, 3, GUILD, BATCH).unwrap_err(),
        EncodeError::NLessThanK { n: 3, k: 4 }
    );
    assert_eq!(
        encode(b"x", 2, MAX_SHARDS + 1, GUILD, BATCH).unwrap_err(),
        EncodeError::NTooLarge {
            n: MAX_SHARDS + 1,
            max: MAX_SHARDS,
        }
    );

    let oversized = vec![0u8; MAX_TOTAL_BYTES as usize + 1];
    assert_eq!(
        encode(&oversized, 1, 1, GUILD, BATCH).unwrap_err(),
        EncodeError::InputTooLarge {
            size: MAX_TOTAL_BYTES + 1,
            max: MAX_TOTAL_BYTES,
        }
    );

    let errors = [
        EncodeError::KZero,
        EncodeError::NLessThanK { n: 3, k: 4 },
        EncodeError::NTooLarge {
            n: MAX_SHARDS + 1,
            max: MAX_SHARDS,
        },
        EncodeError::InputTooLarge {
            size: MAX_TOTAL_BYTES + 1,
            max: MAX_TOTAL_BYTES,
        },
    ];
    for left in 0..errors.len() {
        for right in left + 1..errors.len() {
            assert_ne!(
                errors[left], errors[right],
                "bounds errors are not distinct"
            );
        }
    }
}

#[test]
fn merkle_root_commits_to_hash_set() {
    assert_eq!(merkle_root(&[]), [0u8; 32]);

    let mut hashes = vec![[0u8; 32]; 5];
    for (index, hash) in hashes.iter_mut().enumerate() {
        hash[0] = index as u8;
    }
    let root = merkle_root(&hashes);

    hashes[3][7] ^= 0x01;
    assert_ne!(root, merkle_root(&hashes));

    // Order matters: swapping two leaves changes the root.
    let mut swapped = vec![[0u8; 32]; 5];
    for (index, hash) in swapped.iter_mut().enumerate() {
        hash[0] = index as u8;
    }
    swapped.swap(1, 2);
    assert_ne!(root, merkle_root(&swapped));
}

#[test]
fn throughput_1_mib() {
    let bytes = vec![0xa5u8; 1024 * 1024];
    let (k, n) = (4, 7);

    let start = Instant::now();
    let (manifest, shards) = encode_ok(&bytes, k, n);
    let encode_time = start.elapsed();

    // Keep one data shard and all parity shards, so decoding has to rebuild
    // three data shards from parity rather than reading them back.
    let kept: Vec<usize> = (n - k..n).collect();
    let start = Instant::now();
    let rebuilt = reconstruct(&manifest, &keep(&shards, &kept)).expect("4 of 7 rebuild");
    let decode_time = start.elapsed();

    assert_eq!(rebuilt, bytes);

    let mib = 1.0_f64;
    println!(
        "1 MiB k={k} n={n}: encode {encode_time:?} ({:.1} MiB/s), \
         decode from {k} of {n} {decode_time:?} ({:.1} MiB/s), \
         parity overhead n/k = {:.2}",
        mib / encode_time.as_secs_f64(),
        mib / decode_time.as_secs_f64(),
        n as f64 / k as f64,
    );
}
