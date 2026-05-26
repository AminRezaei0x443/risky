//! Run local fixtures through a SparsePages-backed Runtime to prove the
//! generic refactor works for both backends.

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
    Some(Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap())
}

#[test]
fn arith_on_sparse_backend() {
    let Some(module) = load("arith") else { return };
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    assert!(matches!(rt.run(), RunOutcome::Exited(98)));
}

#[test]
fn hello_on_sparse_backend() {
    let Some(module) = load("hello") else { return };
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;
    assert!(matches!(rt.run(), RunOutcome::Exited(0)));
    assert_eq!(rt.syscalls.captured_stdout, b"hello from risky\n");
}

#[test]
fn musl_hello_on_sparse_backend() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: musl_hello not built");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;
    assert!(matches!(rt.run(), RunOutcome::Exited(0)));
    assert_eq!(rt.syscalls.captured_stdout, b"hello from musl\n");
}

/// M10.6: SparsePages JIT now compiles + dispatches. Helper-only
/// path (no inline fast-path until M10.6b lands the page-walk).
#[cfg(target_arch = "aarch64")]
#[test]
fn jit_engine_works_on_sparse_backend_arith() {
    let Some(module) = load("arith") else { return };
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    assert!(matches!(rt.run_jit(), RunOutcome::Exited(98)));
}

#[cfg(target_arch = "aarch64")]
#[test]
fn jit_engine_works_on_sparse_backend_hello() {
    let Some(module) = load("hello") else { return };
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;
    assert!(matches!(rt.run_jit(), RunOutcome::Exited(0)));
    assert_eq!(rt.syscalls.captured_stdout, b"hello from risky\n");
}

#[cfg(target_arch = "aarch64")]
#[test]
fn jit_engine_works_on_sparse_backend_musl_hello() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: musl_hello not built");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    rt.syscalls.passthrough_io = false;
    assert!(matches!(rt.run_jit(), RunOutcome::Exited(0)));
    assert_eq!(rt.syscalls.captured_stdout, b"hello from musl\n");
}

#[test]
fn fast_engine_works_on_sparse_backend() {
    let Some(module) = load("arith") else { return };
    let mut rt = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    assert!(matches!(rt.run_fast(), RunOutcome::Exited(98)));
}
