//! M8 profiling spike: dump per-block stats for hot benches after a
//! JIT run, so we can see where time goes before committing to the
//! optimizing-tier work.
//!
//! Runs the sha256 / base64 / fib bench ELFs through the JIT, then
//! reports for each compiled block: guest instruction count, host
//! byte size, derived host-bytes-per-guest-op ratio, and link-site
//! count. Sorted descending by host_bytes so the heaviest blocks
//! surface first.
//!
//! Not assertive — purely diagnostic. Run with `cargo test --release
//! -p risky-runtime --test jit_block_stats_spike -- --nocapture`.

#![cfg(target_arch = "aarch64")]

use risky_runtime::{Module, ModuleConfig, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn dump(name: &str) {
    let path = fixture_path(name);
    if !path.exists() {
        eprintln!("skip: {path:?} not built");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;
    let _ = rt.run_jit();

    let mut stats = module.jit_stats();
    stats.sort_by(|a, b| b.host_bytes.cmp(&a.host_bytes));

    let total_bytes: usize = stats.iter().map(|s| s.host_bytes).sum();
    let total_guest_ops: u64 = stats.iter().map(|s| u64::from(s.instr_count)).sum();
    let total_link_sites: usize = stats.iter().map(|s| s.link_sites).sum();

    eprintln!("\n========================================");
    eprintln!("== {name}");
    eprintln!("========================================");
    eprintln!(
        "  {} blocks, {} bytes total, {} guest ops total, {} link sites total",
        stats.len(),
        total_bytes,
        total_guest_ops,
        total_link_sites,
    );
    if total_guest_ops > 0 {
        eprintln!(
            "  avg host bytes / guest op = {:.1} ({} host instrs / op)",
            total_bytes as f64 / total_guest_ops as f64,
            (total_bytes as f64 / total_guest_ops as f64) / 4.0,
        );
    }
    eprintln!("\nTop 10 by host_bytes:");
    eprintln!(
        "  {:>10}  {:>5}  {:>6}  {:>6}  {:>5}",
        "pc", "ops", "bytes", "B/op", "links",
    );
    for s in stats.iter().take(10) {
        let ratio = if s.instr_count > 0 {
            s.host_bytes as f64 / s.instr_count as f64
        } else {
            0.0
        };
        eprintln!(
            "  {:>#10x}  {:>5}  {:>6}  {:>5.1}  {:>5}",
            s.start_pc, s.instr_count, s.host_bytes, ratio, s.link_sites,
        );
    }
}

#[test]
fn dump_sha256_stats() {
    dump("sha256_1mib");
}

#[test]
fn dump_base64_stats() {
    dump("base64_decode");
}

#[test]
fn dump_fib_stats() {
    dump("fib");
}

#[test]
fn dump_memcpy_stats() {
    dump("memcpy");
}
