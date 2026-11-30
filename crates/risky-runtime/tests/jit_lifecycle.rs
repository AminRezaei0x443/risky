//! Native code a runtime reaches belongs to that runtime's module, even
//! when its CPU state came from another runtime.
//!
//! `Cpu64::ibc` caches native entry points for indirect jumps. A snapshot,
//! `reset`, or `cpu_mut` copies the CPU state, so the cache must not let one
//! runtime jump into code another module compiled (possibly freed since).

#![cfg(all(feature = "snapshot", feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig, Trap};

const BASE: u64 = 0x10000;
const ITERATIONS: u64 = 2000;

/// A static RV64 ELF with `code` at [`BASE`].
fn elf(code: &[u32]) -> Vec<u8> {
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut o = vec![0u8; 0x1000];
    o[0..4].copy_from_slice(b"\x7fELF");
    o[4] = 2; // 64-bit
    o[5] = 1; // little-endian
    o[6] = 1;
    o[0x10..0x12].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    o[0x12..0x14].copy_from_slice(&243u16.to_le_bytes()); // EM_RISCV
    o[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
    o[0x18..0x20].copy_from_slice(&BASE.to_le_bytes());
    o[0x20..0x28].copy_from_slice(&0x40u64.to_le_bytes());
    o[0x34..0x36].copy_from_slice(&64u16.to_le_bytes());
    o[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
    o[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes());
    let ph = 0x40;
    o[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    o[ph + 4..ph + 8].copy_from_slice(&5u32.to_le_bytes()); // R+X
    o[ph + 8..ph + 16].copy_from_slice(&0x1000u64.to_le_bytes());
    o[ph + 16..ph + 24].copy_from_slice(&BASE.to_le_bytes());
    o[ph + 24..ph + 32].copy_from_slice(&BASE.to_le_bytes());
    o[ph + 32..ph + 40].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    o[ph + 40..ph + 48].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
    o[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
    o.extend_from_slice(&bytes);
    o
}

/// Call a function through `jalr` [`ITERATIONS`] times. The function adds
/// `step` (1 or 2) to `a0`, and the code after each call adds `step` to
/// `a1`. Calls and returns are indirect jumps, so the JIT caches both
/// targets in `Cpu64::ibc`; running either block of the other module would
/// change a counter.
fn program(step: u32) -> Vec<u32> {
    vec![
        0x7d00_0493,                // li s1, 2000
        0x0000_0417,                // auipc s0, 0
        0x01c4_0413,                // addi s0, s0, 28 (s0 = func)
        0x0004_00e7,                // loop: jalr ra, 0(s0)
        0x0005_8593 | (step << 20), // addi a1, a1, step
        0xfff4_8493,                // addi s1, s1, -1
        0xfe04_9ae3,                // bnez s1, loop
        0x0010_0073,                // ebreak
        0x0005_0513 | (step << 20), // func: addi a0, a0, step
        0x0000_8067,                // ret
    ]
}

fn module(step: u32) -> Module {
    Module::from_elf(elf(&program(step)), &ModuleConfig::new()).unwrap()
}

/// Run `module` with the JIT until about half the iterations are done and
/// return its snapshot.
fn snapshot_halfway(module: &Module) -> risky_runtime::Snapshot {
    let mut rt = Runtime::instantiate(module, RuntimeConfig::default()).unwrap();
    rt.limits_mut().instruction_limit = ITERATIONS * 5 / 2;
    let outcome = rt.run_jit();
    assert!(matches!(outcome, RunOutcome::LimitReached(_)), "{outcome:?}");
    let a0 = rt.cpu().x(10);
    assert!(a0 > 0 && a0 < ITERATIONS, "a0 = {a0}");
    rt.snapshot()
}

/// Finish the run and return `(a0, a1)`.
fn finish(rt: &mut Runtime) -> (u64, u64) {
    rt.limits_mut().instruction_limit = 0;
    let outcome = rt.run_jit();
    assert!(matches!(outcome, RunOutcome::Trapped(Trap::Breakpoint { .. })), "{outcome:?}");
    (rt.cpu().x(10), rt.cpu().x(11))
}

/// The counters after finishing with module B (`step` 2) from `snap`.
fn expected_with_b(snap: &risky_runtime::Snapshot) -> (u64, u64) {
    let (a0, a1) = (snap.cpu.x(10), snap.cpu.x(11));
    (a0 + 2 * (ITERATIONS - a0), a1 + 2 * (ITERATIONS - a1))
}

#[test]
fn restored_cpu_runs_the_new_modules_code() {
    let a = module(1);
    let snap = snapshot_halfway(&a);
    // The rest of the run must use module B's code, which adds 2.
    let b = module(2);
    let mut rt = Runtime::instantiate_from(&b, &snap).unwrap();
    assert_eq!(finish(&mut rt), expected_with_b(&snap));
}

#[test]
fn reset_into_another_module_runs_that_modules_code() {
    let a = module(1);
    let snap = snapshot_halfway(&a);
    let b = module(2);
    let mut rt = Runtime::instantiate(&b, RuntimeConfig::default()).unwrap();
    rt.reset(&snap).unwrap();
    assert_eq!(finish(&mut rt), expected_with_b(&snap));
}

#[test]
fn copied_cpu_runs_the_new_modules_code() {
    let a = module(1);
    let snap = snapshot_halfway(&a);
    let b = module(2);
    let mut rt = Runtime::instantiate(&b, RuntimeConfig::default()).unwrap();
    *rt.cpu_mut() = snap.cpu.clone();
    assert_eq!(finish(&mut rt), expected_with_b(&snap));
}

#[test]
fn restoring_after_the_original_module_is_dropped_is_safe() {
    // The original module's native code is unmapped before the restored
    // runtime runs: jumping into it would be a use after free.
    let snap = {
        let a = module(1);
        snapshot_halfway(&a)
    };
    let reloaded = module(1);
    let mut rt = Runtime::instantiate_from(&reloaded, &snap).unwrap();
    assert_eq!(finish(&mut rt), (ITERATIONS, ITERATIONS));
}

#[cfg(feature = "sparse")]
#[test]
fn sparse_template_instantiated_for_another_module_runs_that_modules_code() {
    let a = module(1);
    let mut template = Runtime::instantiate_sparse(&a, RuntimeConfig::default()).unwrap();
    template.limits_mut().instruction_limit = ITERATIONS * 5 / 2;
    let outcome = template.run_jit();
    assert!(matches!(outcome, RunOutcome::LimitReached(_)), "{outcome:?}");
    let (a0, a1) = (template.cpu().x(10), template.cpu().x(11));
    let b = module(2);
    let mut rt = Runtime::instantiate_sparse_from(&b, &template);
    rt.limits_mut().instruction_limit = 0;
    let outcome = rt.run_jit();
    assert!(matches!(outcome, RunOutcome::Trapped(Trap::Breakpoint { .. })), "{outcome:?}");
    assert_eq!((rt.cpu().x(10), rt.cpu().x(11)), (a0 + 2 * (ITERATIONS - a0), a1 + 2 * (ITERATIONS - a1)));
}
