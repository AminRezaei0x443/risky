//! `Limits::output_byte_limit` bounds what the guest writes to stdout and
//! stderr. Uses the `hello` fixture, which writes 17 bytes and exits 0.

use risky_runtime::{Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn hello() -> Option<Module> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/hello/target/riscv64imac-unknown-none-elf/release/hello");
    if !path.exists() {
        eprintln!("skip: {path:?} not built (run elfs/build.sh hello)");
        return None;
    }
    Some(Module::from_elf(std::fs::read(path).unwrap(), &ModuleConfig::new()).unwrap())
}

fn run(module: &Module, limit: u64) -> (RunOutcome, Vec<u8>, u64) {
    let config = RuntimeConfig {
        limits: Limits {
            output_byte_limit: limit,
            ..Limits::default()
        },
        ..RuntimeConfig::default()
    };
    let mut runtime = Runtime::instantiate(module, config).unwrap();
    runtime.syscalls.passthrough_io = false;
    let outcome = runtime.run();
    let counted = runtime.limit_state().output_bytes;
    (outcome, runtime.syscalls.captured_stdout.clone(), counted)
}

#[test]
fn writes_within_the_limit_are_counted() {
    let Some(module) = hello() else { return };
    let (outcome, stdout, counted) = run(&module, 17);
    assert!(matches!(outcome, RunOutcome::Exited(0)), "{outcome:?}");
    assert_eq!(stdout, b"hello from risky\n");
    assert_eq!(counted, 17);
}

#[test]
fn a_write_past_the_limit_ends_the_run_before_it_executes() {
    let Some(module) = hello() else { return };
    let (outcome, stdout, counted) = run(&module, 16);
    assert!(
        matches!(outcome, RunOutcome::LimitReached("output_byte_limit")),
        "{outcome:?}"
    );
    assert!(
        stdout.is_empty(),
        "nothing is captured from the rejected write"
    );
    assert_eq!(counted, 0);
}

#[test]
fn zero_means_unlimited() {
    let Some(module) = hello() else { return };
    let (outcome, _, counted) = run(&module, 0);
    assert!(matches!(outcome, RunOutcome::Exited(0)), "{outcome:?}");
    assert_eq!(counted, 17);
}
