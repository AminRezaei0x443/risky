//! Verification of trace-tier instruction-fuel behavior.
#![cfg(all(feature = "cranelift", target_arch = "x86_64"))]

use risky_runtime::{Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

fn build_elf(prog: &[u32]) -> Vec<u8> {
    const ENTRY: u64 = 0x1_0000;
    let text: Vec<u8> = prog.iter().flat_map(|w| w.to_le_bytes()).collect();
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

fn w16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn w32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn w64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// A 66-instruction loop whose back-edge is indirect. The ordinary block
/// linker cannot chain the `jalr`, while the trace recorder can guard it.
fn long_indirect_loop() -> Vec<u8> {
    let mut prog = vec![0x0000_0297]; // auipc t0, 0 => t0 = loop head
    prog.extend(std::iter::repeat_n(0x0000_0013, 64)); // 64 × nop
    prog.push(0x0002_8067); // jalr x0, t0, 0
    build_elf(&prog)
}

fn jal(rd: u8, imm: i32) -> u32 {
    let u = imm as u32;
    ((u >> 20) & 1) << 31
        | ((u >> 1) & 0x3ff) << 21
        | ((u >> 11) & 1) << 20
        | ((u >> 12) & 0xff) << 12
        | u32::from(rd) << 7
        | 0x6f
}

/// Alternates branch direction every iteration, so any one-path trace exits
/// after at most two iterations and should be adaptively disabled.
fn alternating_loop() -> Vec<u8> {
    build_elf(&[
        0x0012_c293, // xori t0, t0, 1
        0x0002_8463, // beq  t0, x0, +8
        jal(0, -8),  // odd path -> head
        jal(0, -12), // even path -> head
    ])
}

#[test]
fn trace_respects_exact_remaining_instruction_fuel() {
    const LIMIT: u64 = 100_003;
    // This test binary owns its process environment.
    unsafe {
        std::env::set_var("RISKY_TRACE", "1");
        std::env::set_var("RISKY_TRACE_THRESHOLD", "2");
    }

    let module = Module::from_elf(long_indirect_loop(), &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.limits = Limits {
        instruction_limit: LIMIT,
        ..Limits::default()
    };
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run_jit();

    assert!(
        matches!(outcome, RunOutcome::LimitReached("instruction_limit")),
        "{outcome:?}"
    );
    assert_eq!(
        rt.cpu().instret,
        LIMIT,
        "trace must hand the sub-iteration tail to exact single-step execution"
    );
    let stats = risky_jit::trace::stats();
    assert!(
        stats.installed >= 1,
        "test must exercise an installed trace: {stats:?}"
    );
    assert!(
        stats.retired_in_traces > 0,
        "trace must retire guest work: {stats:?}"
    );

    risky_jit::trace::reset_stats();
    unsafe {
        std::env::set_var("RISKY_TRACE_DEOPT_AFTER", "2");
    }
    let module = Module::from_elf(alternating_loop(), &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.limits = Limits {
        instruction_limit: 100_000,
        ..Limits::default()
    };
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    assert!(matches!(
        rt.run_jit(),
        RunOutcome::LimitReached("instruction_limit")
    ));
    let stats = risky_jit::trace::stats();
    assert!(
        stats.low_value_exits >= 2,
        "alternating path must miss guards: {stats:?}"
    );
    assert!(
        stats.deoptimized >= 1,
        "low-value trace must be disabled: {stats:?}"
    );
}
