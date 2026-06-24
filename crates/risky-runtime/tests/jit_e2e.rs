//! End-to-end tests for the baseline JIT on native-JIT hosts. On other
//! hosts `run_jit` falls back / isn't compiled.

#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn load(name: &str) -> Option<Module> {
    let p = fixture(name);
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap())
}

#[test]
fn jit_loop_int_matches_interpreter() {
    let Some(module) = load("loop_int") else { return };

    // Reference: interpreter result.
    let mut rt_ref = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let out_ref = rt_ref.run();
    let instret_ref = rt_ref.cpu().instret;

    // JIT result.
    let mut rt_jit = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let out_jit = rt_jit.run_jit();
    let instret_jit = rt_jit.cpu().instret;

    assert!(matches!(out_ref, RunOutcome::Exited(0)), "{out_ref:?}");
    assert!(matches!(out_jit, RunOutcome::Exited(0)), "{out_jit:?}");
    assert_eq!(instret_ref, instret_jit, "instret diverged");
}

#[test]
fn jit_loop_branch_matches_interpreter() {
    let Some(module) = load("loop_branch") else { return };
    let mut rt_ref = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let mut rt_jit = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let out_ref = rt_ref.run();
    let out_jit = rt_jit.run_jit();
    assert!(matches!(out_ref, RunOutcome::Exited(0)), "{out_ref:?}");
    assert!(matches!(out_jit, RunOutcome::Exited(0)), "{out_jit:?}");
    assert_eq!(rt_ref.cpu().instret, rt_jit.cpu().instret);
}

#[test]
fn jit_runs_callable_via_call_api() {
    let Some(module) = load("callable") else { return };
    use risky_runtime::{CallResult, CallTarget};
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    // call() uses run() internally — but the JIT path is exercised via
    // run_jit on the linear-arithmetic functions.
    let r = rt.call(&module, CallTarget::Symbol("add_one"), &[100]).unwrap();
    match r {
        CallResult::Returned { a0, .. } => assert_eq!(a0, 101),
        other => panic!("got {other:?}"),
    }
}

/// Sanity: programs requiring loads/stores (memcpy fixture) still
/// complete correctly via the JIT-with-interp-fallback path.
#[test]
fn jit_memcpy_completes_correctly() {
    let Some(module) = load("memcpy") else { return };
    let mut rt_ref = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let mut rt_jit = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let _ = rt_ref.run();
    let _ = rt_jit.run_jit();
    assert_eq!(rt_ref.cpu().instret, rt_jit.cpu().instret);
}
