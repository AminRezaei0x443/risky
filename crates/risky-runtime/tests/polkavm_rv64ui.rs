//! Run the rv64ui test binaries that PolkaVM ships in
//! `.local/polkavm/guest-programs/riscv-tests/output/rv64ui/`.
//!
//! These are riscv-tests sources rebuilt with a custom convention:
//! - `RVTEST_PASS` ⇒ `j _finish; li ra, 0xffff0000; ret`. The CPU ends up
//!   trying to fetch from `0xffff0000`, which is unmapped — we treat
//!   `InstructionFault { pc: 0xffff0000 }` as PASS.
//! - `RVTEST_FAIL` ⇒ `unimp`. Any `IllegalInstruction` trap is FAIL.
//!
//! Skipped (by upstream `build.rb` and/or risky M0 scope):
//! - `fence_i` (self-modifying), `auipc` (addend relocs), `lrsc` (multi-hart),
//! - M-extension and A-extension tests live in separate subdirs.
//!
//! Known-skip in risky M0:
//! - `ma_data.elf` — exercises misaligned data accesses. Per DESIGN-v1
//!   `ContigArena` traps on misaligned access (the spec permits this).
//!   When a sparse-pages backend with misalignment support lands, this
//!   skip should be removed.

const SKIPPED: &[&str] = &["ma_data.elf"];

use risky_core::Trap;
use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::fs;
use std::path::{Path, PathBuf};

const PASS_PC: u64 = 0xffff0000;

const RV64UI_DIR: &str =
    "../../.local/polkavm/guest-programs/riscv-tests/output/rv64ui";
const RV64UM_DIR: &str =
    "../../.local/polkavm/guest-programs/riscv-tests/output/rv64um";
const RV64UC_DIR: &str =
    "../../.local/polkavm/guest-programs/riscv-tests/output/rv64uc";
const RV64UA_DIR: &str =
    "../../.local/polkavm/guest-programs/riscv-tests/output/rv64ua";

#[derive(Debug)]
enum TestResult {
    Pass,
    Fail(String),
}

fn run_one(elf_path: &Path) -> TestResult {
    let bytes = match fs::read(elf_path) {
        Ok(b) => b,
        Err(e) => return TestResult::Fail(format!("read: {e}")),
    };
    let module = match Module::from_elf(bytes, &ModuleConfig::new()) {
        Ok(m) => m,
        Err(e) => return TestResult::Fail(format!("load: {e}")),
    };
    let mut cfg = RuntimeConfig::default();
    cfg.mem_base = 0;
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.limits.instruction_limit = 5_000_000;
    cfg.linux_stack = false; // tests don't want a Linux stack
    let mut rt = match Runtime::instantiate(&module, cfg) {
        Ok(r) => r,
        Err(e) => return TestResult::Fail(format!("instantiate: {e}")),
    };
    match rt.run() {
        RunOutcome::Trapped(Trap::InstructionFault { pc }) if pc == PASS_PC => TestResult::Pass,
        RunOutcome::Trapped(Trap::IllegalInstruction { pc, raw }) => {
            TestResult::Fail(format!("illegal instr at pc={pc:#x} raw={raw:#x}"))
        }
        other => TestResult::Fail(format!("{other:?}")),
    }
}

fn list_elfs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("elf"))
        .collect();
    v.sort();
    v
}

#[test]
fn rv64ui_simple_passes() {
    let p = PathBuf::from(RV64UI_DIR).join("simple.elf");
    if !p.exists() {
        eprintln!("skip: {p:?} not present");
        return;
    }
    match run_one(&p) {
        TestResult::Pass => {}
        TestResult::Fail(reason) => panic!("simple.elf FAILED: {reason}"),
    }
}

fn run_corpus(label: &str, dir: &Path) {
    if !dir.exists() {
        eprintln!("skip: {dir:?} not present");
        return;
    }
    let elfs = list_elfs(dir);
    let mut pass = Vec::new();
    let mut fail = Vec::new();
    let mut skipped = Vec::new();
    for elf in &elfs {
        let name = elf.file_name().unwrap().to_string_lossy().to_string();
        if SKIPPED.contains(&name.as_str()) {
            skipped.push(name);
            continue;
        }
        match run_one(elf) {
            TestResult::Pass => pass.push(name),
            TestResult::Fail(r) => fail.push((name, r)),
        }
    }
    let runnable = elfs.len() - skipped.len();
    eprintln!(
        "\n{label} results: {}/{} passed (skipped: {})",
        pass.len(),
        runnable,
        if skipped.is_empty() { "none".into() } else { skipped.join(", ") },
    );
    if !fail.is_empty() {
        eprintln!("FAILURES:");
        for (n, r) in &fail {
            eprintln!("  {n}: {r}");
        }
    }
    assert!(fail.is_empty(), "{label}: {} test(s) failed", fail.len());
}

#[test]
fn rv64ui_corpus() {
    run_corpus("rv64ui", &PathBuf::from(RV64UI_DIR));
}

#[test]
fn rv64um_corpus() {
    run_corpus("rv64um", &PathBuf::from(RV64UM_DIR));
}

#[test]
fn rv64uc_corpus() {
    run_corpus("rv64uc", &PathBuf::from(RV64UC_DIR));
}

#[test]
fn rv64ua_corpus() {
    run_corpus("rv64ua", &PathBuf::from(RV64UA_DIR));
}
