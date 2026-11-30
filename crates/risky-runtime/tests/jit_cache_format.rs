//! The on-disk JIT cache format: valid files round-trip, and corrupt counts
//! are rejected without large allocations.

#![cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]

use risky_runtime::jit_cache_fuzzing::{cache_file, cache_round_trip};

const HASH: [u8; 32] = [7; 32];

#[test]
fn valid_files_round_trip() {
    for blocks in [vec![], vec![(0x1000, vec![0xc3; 24], vec![8, 16]), (0x2000, vec![], vec![])]] {
        let file = cache_file(&HASH, &blocks);
        assert_eq!(cache_round_trip(&file, &HASH), Some(file.clone()));
        // Any other module hash, a truncation, or a trailing byte is rejected.
        assert_eq!(cache_round_trip(&file, &[8; 32]), None);
        assert_eq!(cache_round_trip(&file[..file.len() - 1], &HASH), None);
        let mut longer = file.clone();
        longer.push(0);
        assert_eq!(cache_round_trip(&longer, &HASH), None);
    }
}

/// A block count of 2^32 - 1 used to reserve that many entries up front
/// (about 300 GiB), aborting the host before the file was found to be short.
#[test]
fn huge_counts_are_rejected_cheaply() {
    let mut file = cache_file(&HASH, &[]);
    let n = file.len();
    file[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(cache_round_trip(&file, &HASH), None);

    // The same for a block's link-site count.
    let mut file = cache_file(&HASH, &[(0x1000, vec![0; 16], vec![])]);
    let link_count_at = file.len() - 16 - 4;
    file[link_count_at..link_count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(cache_round_trip(&file, &HASH), None);
}
