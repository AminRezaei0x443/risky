//! Gas/metering probe (M23 groundwork): what the instruction-limit
//! machinery guarantees today, demonstrated as tests.
//!
//! Established properties:
//! 1. **Counting is exact and engine-independent** — a program that
//!    runs to completion retires the identical `instret` on
//!    ref/fast/jit (and, per the showdown report, matches libriscv
//!    within startup bookkeeping).
//! 2. **Enforcement is lazy** — the run stops *at or after* the limit:
//!    per-instruction on ref (exact), per-256-batch on fast, and per
//!    dispatch on the JIT — where a warm, linked block chain can retire
//!    up to JIT_LINK_BUDGET × max-block-size instructions between
//!    checks.
//! 3. **Same-configuration runs are deterministic**, but the JIT's
//!    abort point *depends on cache warmth* (cold vs warm runs of the
//!    same module can stop at different retired counts past the
//!    limit). A consensus-grade gas scheme must therefore either pin
//!    the engine + cache state or use exact (fuel-style) enforcement —
//!    the M23 plan.

use risky_runtime::{Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

fn build_elf(prog: &[u32]) -> Vec<u8> {
    const ENTRY: u64 = 0x10000;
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
fn w16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
fn w32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn w64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

/// Count down from 1000, then exit(0). Deterministic instruction count.
fn countdown_elf() -> Vec<u8> {
    build_elf(&[
        0x3e800293, // addi t0, x0, 1000
        0xfff28293, // addi t0, t0, -1     <- loop
        0xfe029ee3, // bne  t0, x0, -4
        0x00000513, // addi a0, x0, 0
        0x05d00893, // addi a7, x0, 93
        0x00000073, // ecall
    ])
}

/// Infinite loop (jal x0, 0).
fn looping_elf() -> Vec<u8> {
    build_elf(&[0x0000006f])
}

enum Eng {
    Ref,
    Fast,
    Jit,
}

fn run_with_limit(module: &Module, eng: &Eng, limit: u64) -> (RunOutcome, u64) {
    let mut cfg = RuntimeConfig::default();
    cfg.limits = Limits { instruction_limit: limit, ..Limits::default() };
    let mut rt = Runtime::instantiate(module, cfg).unwrap();
    rt.syscalls.passthrough_io = false;
    let out = match eng {
        Eng::Ref => rt.run(),
        Eng::Fast => rt.run_fast(),
        Eng::Jit => rt.run_jit(),
    };
    (out, rt.cpu().instret)
}

#[test]
fn counting_is_exact_and_engine_independent() {
    let module = Module::from_elf(countdown_elf(), &ModuleConfig::new()).unwrap();
    let mut counts = Vec::new();
    for eng in [Eng::Ref, Eng::Fast, Eng::Jit] {
        let (out, instret) = run_with_limit(&module, &eng, 0);
        assert!(matches!(out, RunOutcome::Exited(0)), "{out:?}");
        counts.push(instret);
    }
    assert_eq!(counts[0], counts[1], "ref vs fast retired count");
    assert_eq!(counts[0], counts[2], "ref vs jit retired count");
    // 1 (li) + 1000 * 2 (loop) + 2 (li a0 / li a7); the exiting ecall
    // itself is not retired (the run ends inside it).
    assert_eq!(counts[0], 2003, "arithmetic retirement count");
}

#[test]
fn enforcement_is_at_or_after_the_limit_with_bounded_overshoot() {
    const LIMIT: u64 = 100_000;
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();

    let (out, ref_i) = run_with_limit(&module, &Eng::Ref, LIMIT);
    assert!(matches!(out, RunOutcome::LimitReached("instruction_limit")), "{out:?}");
    let (out, fast_i) = run_with_limit(&module, &Eng::Fast, LIMIT);
    assert!(matches!(out, RunOutcome::LimitReached("instruction_limit")), "{out:?}");
    let (out, jit_i) = run_with_limit(&module, &Eng::Jit, LIMIT);
    assert!(matches!(out, RunOutcome::LimitReached("instruction_limit")), "{out:?}");

    println!("instret at abort: ref={ref_i} fast={fast_i} jit(cold)={jit_i} (limit {LIMIT})");

    // Never stop early.
    assert!(ref_i >= LIMIT && fast_i >= LIMIT && jit_i >= LIMIT);
    // ref checks per instruction: exact.
    assert_eq!(ref_i, LIMIT, "reference engine should be instruction-exact");
    // fast checks per 256-retirement batch.
    assert!(fast_i < LIMIT + 256, "fast overshoot must stay under one batch");
    // jit checks per dispatch; a linked chain can retire up to
    // JIT_LINK_BUDGET (4096) blocks × 256 instrs between checks. The
    // 1-instr self-loop block here keeps it far smaller in practice.
    assert!(jit_i < LIMIT + 4096 * 256, "jit overshoot must stay under the link-budget bound");
}

#[test]
fn same_configuration_abort_points_are_deterministic() {
    const LIMIT: u64 = 100_000;
    let module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    for eng in [Eng::Ref, Eng::Fast, Eng::Jit] {
        // Note: for Jit the first call warms the shared cache; compare
        // the *second and third* runs (identical warm configuration).
        let (_, a) = run_with_limit(&module, &eng, LIMIT);
        let (_, b) = run_with_limit(&module, &eng, LIMIT);
        let (_, c) = run_with_limit(&module, &eng, LIMIT);
        assert_eq!(b, c, "repeat runs under identical config must abort identically");
        let _ = a;
    }
}

#[test]
fn jit_abort_point_depends_on_cache_warmth() {
    // The documented caveat, pinned as a test: the JIT's limit-check
    // granularity is per *dispatch*, and a warm cache links blocks into
    // chains — so cold and warm runs of the same module may abort at
    // different retired counts. (For the 1-instruction self-loop here
    // the difference can be zero; this test only demonstrates and
    // documents, it does not assert inequality.)
    const LIMIT: u64 = 10_000;
    let cold_module = Module::from_elf(looping_elf(), &ModuleConfig::new()).unwrap();
    let (_, cold) = run_with_limit(&cold_module, &Eng::Jit, LIMIT);
    let (_, warm) = run_with_limit(&cold_module, &Eng::Jit, LIMIT);
    println!("jit abort instret: cold={cold} warm={warm} (limit {LIMIT})");
    // Both must be within the documented bound; equality is NOT
    // guaranteed — that's exactly why M23 plans fuel-exact enforcement.
    assert!(cold >= LIMIT && warm >= LIMIT);
}
