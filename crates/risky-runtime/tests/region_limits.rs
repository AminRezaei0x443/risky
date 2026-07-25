//! End-to-end verification of M26.4 multi-exit-region formation and fuel.
#![cfg(all(feature = "cranelift", target_arch = "x86_64"))]

use risky_runtime::{Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

fn build_elf(prog: &[u32]) -> Vec<u8> {
    const ENTRY: u64 = 0x1_0000;
    let text: Vec<u8> = prog.iter().flat_map(|word| word.to_le_bytes()).collect();
    let text_off = 0x1000usize;
    let mut out = vec![0u8; text_off + text.len()];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    w16(&mut out, 0x10, 2);
    w16(&mut out, 0x12, 243);
    w32(&mut out, 0x14, 1);
    w64(&mut out, 0x18, ENTRY);
    w64(&mut out, 0x20, 0x40);
    w16(&mut out, 0x34, 64);
    w16(&mut out, 0x36, 56);
    w16(&mut out, 0x38, 1);
    let ph = 0x40;
    w32(&mut out, ph, 1);
    w32(&mut out, ph + 4, 0x5);
    w64(&mut out, ph + 8, text_off as u64);
    w64(&mut out, ph + 0x10, ENTRY);
    w64(&mut out, ph + 0x18, ENTRY);
    w64(&mut out, ph + 0x20, text.len() as u64);
    w64(&mut out, ph + 0x28, text.len() as u64);
    w64(&mut out, ph + 0x30, 0x1000);
    out[text_off..].copy_from_slice(&text);
    out
}

fn w16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn w32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn w64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn jal(rd: u8, imm: i32) -> u32 {
    let bits = imm as u32;
    ((bits >> 20) & 1) << 31
        | ((bits >> 1) & 0x3ff) << 21
        | ((bits >> 11) & 1) << 20
        | ((bits >> 12) & 0xff) << 12
        | u32::from(rd) << 7
        | 0x6f
}

/// Alternates branch direction. A linear trace immediately deoptimizes, while
/// a multi-exit region keeps both arms and their back-edges native.
fn alternating_loop() -> Vec<u8> {
    build_elf(&[
        0x0012_c293, // xori t0, t0, 1
        0x0002_8463, // beq  t0, x0, +8
        jal(0, -8),  // odd path -> head
        jal(0, -12), // even path -> head
    ])
}

#[test]
fn alternating_loop_forms_region_and_stops_on_exact_fuel() {
    const LIMIT: u64 = 200_003;
    // This integration-test binary owns its process environment.
    unsafe {
        std::env::set_var("RISKY_REGION", "1");
        std::env::set_var("RISKY_REGION_SAMPLE_THRESHOLD", "1");
        std::env::set_var("RISKY_REGION_RECORD_ITERS", "8");
        std::env::set_var("RISKY_REGION_MIN_INSTRS", "1");
    }
    risky_jit::trace::reset_stats();

    let module = Module::from_elf(alternating_loop(), &ModuleConfig::new()).unwrap();
    let mut config = RuntimeConfig::default();
    config.limits = Limits {
        instruction_limit: LIMIT,
        ..Limits::default()
    };
    let mut runtime = Runtime::instantiate(&module, config).unwrap();
    // Seed the same sampled-edge signal the baseline JIT publishes at its
    // native safepoint. This isolates region formation/execution from the
    // profiler's deliberately coarse 4,096-edge sampling interval.
    runtime.cpu_mut().jit_edge_to = runtime.cpu().pc;
    runtime.cpu_mut().jit_edge_seq = 1;
    let outcome = runtime.run_jit();

    assert!(
        matches!(outcome, RunOutcome::LimitReached("instruction_limit")),
        "{outcome:?}"
    );
    assert_eq!(runtime.cpu().instret, LIMIT);
    let stats = risky_jit::trace::stats();
    assert!(stats.installed >= 1, "region was not installed: {stats:?}");
    assert!(
        stats.retired_in_traces > 0,
        "region did not execute: {stats:?}"
    );
    assert_eq!(
        stats.branch_exits, 0,
        "both alternating arms should remain in-region: {stats:?}"
    );
}
