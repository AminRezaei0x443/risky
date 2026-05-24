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
