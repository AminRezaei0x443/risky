//! M14: the pre-laid-out `.risky` format — `to_risky` / `from_risky`.

use risky_runtime::{Caps, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn hello_bytes() -> Option<Vec<u8>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/hello/target/riscv64imac-unknown-none-elf/release/hello");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(std::fs::read(&p).unwrap())
}

fn run_hello(module: &Module) -> (RunOutcome, Vec<u8>) {
    let mut rt = Runtime::instantiate(
        module,
        RuntimeConfig::default().with_caps(Caps::permissive_legacy()),
    )
    .unwrap();
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run();
    (outcome, rt.syscalls.captured_stdout.clone())
}

#[test]
fn risky_roundtrip_runs_identically() {
    let Some(bytes) = hello_bytes() else { return };
    let from_elf = Module::from_elf(bytes, &ModuleConfig::new()).unwrap();
    let (elf_outcome, elf_out) = run_hello(&from_elf);
    assert!(matches!(elf_outcome, RunOutcome::Exited(0)));

    // Compile to .risky, reload skipping parse + predecode, run again.
    let blob = from_elf.to_risky();
    assert_eq!(&blob[..8], b"RISKYv01");
    let from_risky = Module::from_risky(&blob, &ModuleConfig::new()).unwrap();

    assert_eq!(from_risky.entry(), from_elf.entry());
    let (risky_outcome, risky_out) = run_hello(&from_risky);
    assert!(matches!(risky_outcome, RunOutcome::Exited(0)));
    assert_eq!(risky_out, elf_out, "output must match from_elf");
    assert_eq!(risky_out, b"hello from risky\n");
}

#[test]
fn risky_bad_magic_is_rejected() {
    use risky_runtime::ModuleError;
    let err = Module::from_risky(b"not a risky blob", &ModuleConfig::new());
    assert!(matches!(err, Err(ModuleError::RiskyFormat)));
}
