//! M17 CoW micro-benchmarks.
//!
//! - `cow/clone_256_pages` — cost of `SparsePages::cow_clone` for a
//!   1 MiB (256-page) image: the per-instance spawn cost at the memory
//!   layer. No page bytes are copied.
//! - `cow/write_fault_4k` — cost of the first write to a shared page:
//!   `Arc::make_mut` copy of 4 KiB + JIT page-cache invalidation. The
//!   M17 target is < 10 µs per page.

use criterion::{Criterion, criterion_group, criterion_main};
use risky_core::{GuestMemory, Perm};
use risky_memory::SparsePages;
use std::hint::black_box;

const PAGES: u64 = 256; // 1 MiB image

fn image() -> SparsePages {
    let mut m = SparsePages::new();
    m.map(0, (PAGES * 4096) as usize, Perm::RW).unwrap();
    for pn in 0..PAGES {
        m.write_u64(pn * 4096, pn).unwrap();
    }
    m
}

fn bench_cow(c: &mut Criterion) {
    let base = image();
    c.bench_function("cow/clone_256_pages", |b| {
        b.iter(|| black_box(base.cow_clone()));
    });

    c.bench_function("cow/write_fault_4k", |b| {
        b.iter_batched(
            || base.cow_clone(),
            // First write to a shared page: the CoW fault path.
            |mut clone| {
                clone.write_u64(0, 0xdead).unwrap();
                black_box(clone)
            },
            criterion::BatchSize::SmallInput,
        );
    });

    // Baseline for comparison: the same write against an already-unshared
    // page (no make_mut copy).
    let mut owned = image();
    c.bench_function("cow/write_unshared_4k", |b| {
        b.iter(|| {
            owned.write_u64(0, 0xbeef).unwrap();
        });
    });
}

criterion_group!(benches, bench_cow);
criterion_main!(benches);
