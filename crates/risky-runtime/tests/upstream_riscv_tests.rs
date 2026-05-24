//! Run upstream `riscv-tests/isa/rv64u*-p-*` binaries.
//!
//! These are real riscv-tests with HTIF `tohost` convention: a write of
//! `1` to the `tohost` symbol means pass; any other non-zero write encodes
//! a failure with `payload >> 1` as the failing sub-test number.
//!
//! Loaded at the canonical `0x80000000` text base, with full M-mode CSR
//! setup running through risky as stubs (`Zicsr` accept/store; mtvec/satp
//! etc. are recorded but never trigger because well-formed tests don't
//! trap).

use risky_core::Trap;
use risky_runtime::{Module, ModuleConfig, RunMode, RunOutcome, Runtime, RuntimeConfig};
use std::fs;
use std::path::{Path, PathBuf};

const ISA_DIR: &str = "../../.local/riscv-tests/isa";

#[derive(Debug)]
enum TestResult {
    Pass,
    Fail(String),
    Skip(String),
}

fn run_one(elf_path: &Path) -> TestResult {
    let bytes = match fs::read(elf_path) {
        Ok(b) => b,
        Err(e) => return TestResult::Skip(format!("read: {e}")),
    };
    let module = match Module::from_elf(bytes, &ModuleConfig::new()) {
        Ok(m) => m,
        Err(e) => return TestResult::Fail(format!("load: {e}")),
    };
    let Some(tohost) = module.symbol("tohost") else {
        return TestResult::Skip("no `tohost` symbol".into());
    };

    let mut cfg = RuntimeConfig::default();
    // Upstream riscv-tests link at 0x80000000.
    cfg.mem_base = 0x8000_0000;
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.linux_stack = false;
    cfg.limits.instruction_limit = 5_000_000;
    cfg.mode = RunMode::TestRunner { tohost_addr: tohost };

    let mut rt = match Runtime::instantiate(&module, cfg) {
        Ok(r) => r,
        Err(e) => return TestResult::Fail(format!("instantiate: {e}")),
    };
    match rt.run() {
        RunOutcome::TestSignal { raw } => {
            if raw == 1 {
                TestResult::Pass
            } else {
                TestResult::Fail(format!("tohost = {raw:#x} (subtest {})", raw >> 1))
            }
        }
        RunOutcome::Exited(c) => TestResult::Fail(format!("exited {c}")),
        RunOutcome::Trapped(t) => TestResult::Fail(trap_msg(&t)),
        RunOutcome::LimitReached(s) => TestResult::Fail(format!("limit: {s}")),
    }
}

fn trap_msg(t: &Trap) -> String {
    match t {
        Trap::IllegalInstruction { pc, raw } => format!("illegal {raw:#x} @ pc={pc:#x}"),
        other => format!("{other:?}"),
    }
}

fn list_corpus(prefix: &str) -> Vec<PathBuf> {
    let dir = PathBuf::from(ISA_DIR);
    if !dir.exists() {
        return Vec::new();
    }
    let mut v: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            n.starts_with(prefix) && !n.ends_with(".dump")
        })
        .collect();
    v.sort();
    v
}

fn run_corpus(label: &str, prefix: &str, skipped: &[&str]) {
    let elfs = list_corpus(prefix);
    if elfs.is_empty() {
        eprintln!("skip: no {prefix}* binaries in {ISA_DIR}");
        return;
    }
    let mut pass = 0usize;
    let mut fail: Vec<(String, String)> = Vec::new();
    let mut skip: Vec<String> = Vec::new();
    for p in &elfs {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if skipped.contains(&name.as_str()) {
            skip.push(name);
            continue;
        }
        match run_one(p) {
            TestResult::Pass => pass += 1,
            TestResult::Fail(r) => fail.push((name, r)),
            TestResult::Skip(r) => skip.push(format!("{name}: {r}")),
        }
    }
    let runnable = elfs.len() - skip.len();
    eprintln!(
        "\n{label}: {pass}/{runnable} passed (skipped: {})",
        if skip.is_empty() { "none".to_string() } else { skip.join(", ") },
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
fn upstream_rv64ui() {
    // ma_data exercises misaligned access — ContigArena traps by design.
    run_corpus("rv64ui", "rv64ui-p-", &["rv64ui-p-ma_data", "rv64ui-p-ma_data.dump"]);
}

#[test]
fn upstream_rv64um() {
    run_corpus("rv64um", "rv64um-p-", &[]);
}

#[test]
fn upstream_rv64ua() {
    run_corpus("rv64ua", "rv64ua-p-", &[]);
}

#[test]
fn upstream_rv64uc() {
    run_corpus("rv64uc", "rv64uc-p-", &[]);
}

#[test]
fn upstream_rv64uf() {
    run_corpus("rv64uf", "rv64uf-p-", &[]);
}

#[test]
fn upstream_rv64ud() {
    run_corpus("rv64ud", "rv64ud-p-", &[]);
}
