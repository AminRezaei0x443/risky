//! Run the prebuilt fixtures from `elfs/<name>/target/.../release/<name>`
//! through the runtime. The fixtures are not built automatically; if the
//! ELF is missing the test prints a skip notice and passes.
//!
//! To produce the binaries: `./elfs/build.sh` from the repo root.

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs")
        .join(name)
        .join("target/riscv64imac-unknown-none-elf/release")
        .join(name)
}

fn run_fixture(name: &str) -> Option<RunOutcome> {
    let path = fixture(name);
    if !path.exists() {
        eprintln!("skip: {path:?} not built (run ./elfs/build.sh)");
        return None;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let cfg = RuntimeConfig::default();
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    Some(rt.run())
}

#[test]
fn arith_exits_with_98() {
    let Some(outcome) = run_fixture("arith") else { return };
    assert!(
        matches!(outcome, RunOutcome::Exited(98)),
        "got {outcome:?}"
    );
}

#[test]
fn echo_argc_returns_argv_count() {
    let path = fixture("echo_argc");
    if !path.exists() {
        eprintln!("skip: {path:?} not built");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.argv = vec![
        b"echo_argc".to_vec(),
        b"alpha".to_vec(),
        b"beta".to_vec(),
        b"gamma".to_vec(),
    ];
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(4)), "got {outcome:?}");
}

#[test]
fn hello_writes_and_exits() {
    let path = fixture("hello");
    if !path.exists() {
        eprintln!("skip: {path:?} not built (run ./elfs/build.sh)");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let cfg = RuntimeConfig::default();
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(0)), "got {outcome:?}");
    assert_eq!(rt.syscalls.captured_stdout, b"hello from risky\n");
}

#[test]
fn musl_hello_world_runs() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: {path:?} not built (see elfs/README.md)");
        return;
    }
    let bytes = std::fs::read(&path).unwrap();
    let module = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let cfg = RuntimeConfig::default();
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(0)), "got {outcome:?}");
    assert_eq!(rt.syscalls.captured_stdout, b"hello from musl\n");
}
