#![no_main]
//! Fuzz the on-disk JIT cache decoder.
//!
//! The cache holds native code, so only trusted processes should write it,
//! but the decoder still reads whatever is on disk. Every input must be
//! either rejected or decoded into blocks that re-encode to exactly the
//! input: the format has one encoding per value and no trailing data. The
//! decoder must also never allocate more than the input can describe.
use libfuzzer_sys::fuzz_target;
use risky_runtime::jit_cache_fuzzing::cache_round_trip;

// The first 32 bytes are the module hash the cache is checked against, so
// real cache files (see `scripts/seed-fuzz.sh`) can be used as seeds. The
// header's helper fingerprint is taken to be this process's, so seeds
// written by another process still reach the block records.
fuzz_target!(|data: &[u8]| {
    let Some((hash, file)) = data.split_first_chunk::<32>() else {
        return;
    };
    if let Some(encoded) = cache_round_trip(file, hash) {
        assert_eq!(encoded, file, "decoding is not the inverse of encoding");
    }
});
