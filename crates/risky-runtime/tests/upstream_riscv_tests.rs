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

#[derive(Copy, Clone)]
enum Engine {
    Ref,
    Fast,
    #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    Jit,
}

#[derive(Debug)]
enum TestResult {
    Pass,
    Fail(String),
    Skip(String),
}

fn run_one_with(elf_path: &Path, engine: Engine) -> TestResult {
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
    cfg.mem_base = 0x8000_0000;
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.linux_stack = false;
    cfg.limits.instruction_limit = 5_000_000;
    cfg.mode = RunMode::TestRunner {
        tohost_addr: tohost,
    };

    let mut rt = match Runtime::instantiate(&module, cfg) {
        Ok(r) => r,
        Err(e) => return TestResult::Fail(format!("instantiate: {e}")),
    };
    let outcome = match engine {
        Engine::Ref => rt.run(),
        Engine::Fast => rt.run_fast(),
        #[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
        Engine::Jit => rt.run_jit(),
    };
    match outcome {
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
        RunOutcome::Halted(r) => TestResult::Fail(format!("halted: {r}")),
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

fn run_corpus_with(label: &str, prefix: &str, skipped: &[&str], engine: Engine) {
    let elfs = list_corpus(prefix);
    let required = std::env::var("RISKY_REQUIRE_ISA").as_deref() == Ok("1");
    if required {
        let expected = match prefix {
            "rv64ui-p-" => 54,
            "rv64um-p-" => 13,
            "rv64ua-p-" => 19,
            "rv64uc-p-" => 1,
            "rv64uf-p-" => 11,
            "rv64ud-p-" => 12,
            _ => panic!("no pinned corpus size for {prefix}"),
        };
        assert_eq!(
            elfs.len(),
            expected,
            "build the pinned corpus with scripts/build-riscv-tests.sh"
        );
    }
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
        match run_one_with(p, engine) {
            TestResult::Pass => pass += 1,
            TestResult::Fail(r) => fail.push((name, r)),
            TestResult::Skip(r) => skip.push(format!("{name}: {r}")),
        }
    }
    let runnable = elfs.len() - skip.len();
    eprintln!(
        "\n{label}: {pass}/{runnable} passed (skipped: {})",
        if skip.is_empty() {
            "none".to_string()
        } else {
            skip.join(", ")
        },
    );
    if !fail.is_empty() {
        eprintln!("FAILURES:");
        for (n, r) in &fail {
            eprintln!("  {n}: {r}");
        }
    }
    if required {
        assert_eq!(
            skip.len(),
            usize::from(prefix == "rv64ui-p-"),
            "unexpected skips: {skip:?}"
        );
    }
    assert!(fail.is_empty(), "{label}: {} test(s) failed", fail.len());
}

fn run_corpus(label: &str, prefix: &str, skipped: &[&str]) {
    run_corpus_with(label, prefix, skipped, Engine::Ref);
}

#[test]
fn upstream_rv64ui() {
    // ma_data exercises misaligned access — ContigArena traps by design.
    run_corpus(
        "rv64ui",
        "rv64ui-p-",
        &["rv64ui-p-ma_data", "rv64ui-p-ma_data.dump"],
    );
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

// ---- same suites, but driven through the fast predecoded interpreter.

#[test]
fn upstream_rv64ui_fast() {
    run_corpus_with(
        "rv64ui[fast]",
        "rv64ui-p-",
        &["rv64ui-p-ma_data", "rv64ui-p-ma_data.dump"],
        Engine::Fast,
    );
}
#[test]
fn upstream_rv64um_fast() {
    run_corpus_with("rv64um[fast]", "rv64um-p-", &[], Engine::Fast);
}
#[test]
fn upstream_rv64ua_fast() {
    run_corpus_with("rv64ua[fast]", "rv64ua-p-", &[], Engine::Fast);
}
#[test]
fn upstream_rv64uc_fast() {
    run_corpus_with("rv64uc[fast]", "rv64uc-p-", &[], Engine::Fast);
}
#[test]
fn upstream_rv64uf_fast() {
    run_corpus_with("rv64uf[fast]", "rv64uf-p-", &[], Engine::Fast);
}
#[test]
fn upstream_rv64ud_fast() {
    run_corpus_with("rv64ud[fast]", "rv64ud-p-", &[], Engine::Fast);
}

// ---- independent JIT conformance pass. Previously the JIT was only
// checked indirectly by the differential diff (jit-vs-ref); these run the full
// rv64u* corpus *through the JIT* and assert the HTIF `tohost == 1` pass
// signal directly, so a JIT regression fails conformance on its own.

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn upstream_rv64ui_jit() {
    run_corpus_with(
        "rv64ui[jit]",
        "rv64ui-p-",
        &["rv64ui-p-ma_data", "rv64ui-p-ma_data.dump"],
        Engine::Jit,
    );
}
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn upstream_rv64um_jit() {
    run_corpus_with("rv64um[jit]", "rv64um-p-", &[], Engine::Jit);
}
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn upstream_rv64ua_jit() {
    run_corpus_with("rv64ua[jit]", "rv64ua-p-", &[], Engine::Jit);
}
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn upstream_rv64uc_jit() {
    run_corpus_with("rv64uc[jit]", "rv64uc-p-", &[], Engine::Jit);
}
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn upstream_rv64uf_jit() {
    run_corpus_with("rv64uf[jit]", "rv64uf-p-", &[], Engine::Jit);
}
#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn upstream_rv64ud_jit() {
    run_corpus_with("rv64ud[jit]", "rv64ud-p-", &[], Engine::Jit);
}
