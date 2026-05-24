//! Snapshot / reset / instantiate_from round-trip tests.

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs")
        .join(name)
        .join("target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn load(name: &str) -> Option<Module> {
    let p = fixture(name);
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    let bytes = std::fs::read(&p).unwrap();
    Some(Module::from_elf(bytes, &ModuleConfig::new()).unwrap())
}

#[test]
fn snapshot_at_entry_then_reset_round_trips_identically() {
    let Some(module) = load("arith") else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let snap = rt.snapshot();

    // Step the runtime through to completion.
    let outcome1 = rt.run();
    assert!(matches!(outcome1, RunOutcome::Exited(98)));
    let cpu1 = rt.cpu().clone();

    // Reset to snapshot, run again — must produce identical state.
    rt.reset(&snap).unwrap();
    let outcome2 = rt.run();
    assert!(matches!(outcome2, RunOutcome::Exited(98)));
    let cpu2 = rt.cpu().clone();
    assert_eq!(cpu1.xregs, cpu2.xregs);
    assert_eq!(cpu1.pc, cpu2.pc);
    assert_eq!(cpu1.instret, cpu2.instret);
}

#[test]
fn snapshot_mid_run_then_reset_preserves_state() {
    // Run musl_hello halfway, snapshot, finish, then reset to mid-run
    // snapshot and finish again — both finishes must agree.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: musl_hello not built");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();

    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;

    // Run musl_hello to completion to learn full instret.
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(0)));
    let full_instret = rt.cpu().instret;
    let full_stdout = rt.syscalls.captured_stdout.clone();

    // Reset to a fresh state, then step to half-way and snapshot.
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;
    let mut cfg = RuntimeConfig::default();
    cfg.limits.instruction_limit = full_instret / 2;
    let _ = rt.run(); // hits limit
    let mid_snap = rt.snapshot();

    // Continue to end — should produce same final stdout.
    rt.limits_mut().instruction_limit = 0;
    let _ = rt.run();
    let final_stdout = rt.syscalls.captured_stdout.clone();
    assert_eq!(final_stdout, full_stdout);

    // Now reset to mid-snapshot and run again — should produce same.
    rt.reset(&mid_snap).unwrap();
    rt.limits_mut().instruction_limit = 0;
    let _ = rt.run();
    let reset_stdout = rt.syscalls.captured_stdout.clone();
    assert_eq!(reset_stdout, full_stdout);
}

#[test]
fn instantiate_from_matches_reset() {
    let Some(module) = load("arith") else { return };
    let rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let snap = rt.snapshot();

    // Two ways to start fresh from snap:
    //   (a) instantiate + reset
    //   (b) instantiate_from
    // Both should yield identical state.
    let mut rt_a = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    rt_a.reset(&snap).unwrap();
    let mut rt_b = Runtime::instantiate_from(&module, &snap).unwrap();

    let oa = rt_a.run();
    let ob = rt_b.run();
    assert!(matches!(oa, RunOutcome::Exited(98)));
    assert!(matches!(ob, RunOutcome::Exited(98)));
    assert_eq!(rt_a.cpu().xregs, rt_b.cpu().xregs);
    assert_eq!(rt_a.cpu().pc, rt_b.cpu().pc);
}
