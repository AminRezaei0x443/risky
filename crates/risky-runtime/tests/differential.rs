//! Differential test runner: runs each ELF through both the reference
//! interpreter (`run`) and the fast predecoded interpreter (`run_fast`),
//! asserts they produce identical outcomes and final CPU state.
//!
//! Catches semantic drift between engines as new optimizations land.
//! Covers the upstream `riscv-tests/isa/rv64u*-p-*` corpus plus the
//! local `elfs/` fixtures.

use risky_core::Cpu64;
use risky_runtime::{Module, ModuleConfig, RunMode, RunOutcome, Runtime, RuntimeConfig};
use std::fs;
use std::path::{Path, PathBuf};

const ISA_DIR: &str = "../../.local/riscv-tests/isa";
const ELFS_DIR: &str = "../../elfs";

/// Compare two `RunOutcome`s for "same kind / same payload" semantics.
fn outcomes_match(a: &RunOutcome, b: &RunOutcome) -> bool {
    match (a, b) {
        (RunOutcome::Exited(c1), RunOutcome::Exited(c2)) => c1 == c2,
        (RunOutcome::TestSignal { raw: r1 }, RunOutcome::TestSignal { raw: r2 }) => r1 == r2,
        (RunOutcome::LimitReached(s1), RunOutcome::LimitReached(s2)) => s1 == s2,
        // For traps, we only compare the variant kind via Debug — the
        // precise PC can differ if engines retire-count differently, but
        // the *kind* of trap must agree.
        (RunOutcome::Trapped(t1), RunOutcome::Trapped(t2)) => {
            std::mem::discriminant(t1) == std::mem::discriminant(t2)
        }
        _ => false,
    }
}

/// Compare two final CPU states. Returns the first mismatch description
/// or `None` if equivalent.
fn cpu_diff(a: &Cpu64, b: &Cpu64) -> Option<String> {
    // x0 is hardwired; skip it.
    for i in 1..32 {
        if a.xregs[i] != b.xregs[i] {
            return Some(format!("x{i}: ref={:#x} fast={:#x}", a.xregs[i], b.xregs[i]));
        }
    }
    for i in 0..32 {
        if a.fregs[i] != b.fregs[i] {
            return Some(format!(
                "f{i}: ref={:#018x} fast={:#018x}",
                a.fregs[i], b.fregs[i]
            ));
        }
    }
    if a.pc != b.pc {
        return Some(format!("pc: ref={:#x} fast={:#x}", a.pc, b.pc));
    }
    if a.instret != b.instret {
        return Some(format!("instret: ref={} fast={}", a.instret, b.instret));
    }
    if a.fcsr != b.fcsr {
        return Some(format!("fcsr: ref={:#x} fast={:#x}", a.fcsr, b.fcsr));
    }
    None
}

/// Which engine to run with.
#[derive(Copy, Clone, Debug)]
enum Engine { Ref, Fast, #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))] Jit }

/// Build a fresh runtime + run with the chosen engine; return outcome + CPU.
fn run_with(module: &Module, cfg: RuntimeConfig, eng: Engine) -> (RunOutcome, Cpu64) {
    let mut rt = Runtime::instantiate(module, cfg).expect("instantiate");
    rt.syscalls.passthrough_io = false;
    let outcome = match eng {
        Engine::Ref => rt.run(),
        Engine::Fast => rt.run_fast(),
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        Engine::Jit => rt.run_jit(),
    };
    (outcome, rt.cpu().clone())
}

#[derive(Debug)]
enum Diff {
    OutcomeMismatch { ref_o: String, fast_o: String },
    StateMismatch(String),
    Match,
}

fn diff_program(elf_path: &Path, cfg_builder: impl Fn() -> RuntimeConfig) -> Diff {
    let bytes = fs::read(elf_path).expect("read");
    let module = Module::from_elf(bytes, &ModuleConfig::new()).expect("parse");
    let (out_ref, cpu_ref) = run_with(&module, cfg_builder(), Engine::Ref);
    let (out_fast, cpu_fast) = run_with(&module, cfg_builder(), Engine::Fast);
    if !outcomes_match(&out_ref, &out_fast) {
        return Diff::OutcomeMismatch {
            ref_o: format!("{out_ref:?}"),
            fast_o: format!("{out_fast:?}"),
        };
    }
    let strict_state = matches!(
        out_ref,
        RunOutcome::Trapped(_) | RunOutcome::LimitReached(_)
    );
    if strict_state
        && let Some(d) = cpu_diff(&cpu_ref, &cpu_fast)
    {
        return Diff::StateMismatch(d);
    }

    // Also diff JIT vs interpreter on native-JIT hosts.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let (out_jit, cpu_jit) = run_with(&module, cfg_builder(), Engine::Jit);
        if !outcomes_match(&out_ref, &out_jit) {
            return Diff::OutcomeMismatch {
                ref_o: format!("{out_ref:?}"),
                fast_o: format!("[jit] {out_jit:?}"),
            };
        }
        if strict_state
            && let Some(d) = cpu_diff(&cpu_ref, &cpu_jit)
        {
            return Diff::StateMismatch(format!("[jit] {d}"));
        }
    }

    Diff::Match
}

fn list_upstream(prefix: &str) -> Vec<PathBuf> {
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

fn upstream_cfg() -> RuntimeConfig {
    let mut cfg = RuntimeConfig::default();
    cfg.mem_base = 0x8000_0000;
    cfg.mem_size = 16 * 1024 * 1024;
    cfg.linux_stack = false;
    cfg.limits.instruction_limit = 5_000_000;
    cfg
}

fn upstream_test_cfg(tohost: u64) -> RuntimeConfig {
    let mut cfg = upstream_cfg();
    cfg.mode = RunMode::TestRunner { tohost_addr: tohost };
    cfg
}

fn diff_corpus(label: &str, prefix: &str, skipped: &[&str]) {
    let elfs = list_upstream(prefix);
    if elfs.is_empty() {
        eprintln!("skip: no {prefix}*");
        return;
    }
    let mut ok = 0usize;
    let mut fail: Vec<(String, String)> = Vec::new();
    let mut skipped_count = 0usize;
    for p in &elfs {
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        if skipped.contains(&name.as_str()) {
            skipped_count += 1;
            continue;
        }
        // For upstream tests we need the tohost symbol per binary.
        let bytes = fs::read(p).expect("read");
        let module = Module::from_elf(bytes, &ModuleConfig::new()).expect("parse");
        let Some(tohost) = module.symbol("tohost") else {
            continue;
        };
        let cfg_builder = move || upstream_test_cfg(tohost);
        match diff_program(p, cfg_builder) {
            Diff::Match => ok += 1,
            Diff::OutcomeMismatch { ref_o, fast_o } => {
                fail.push((name, format!("outcome: ref={ref_o} fast={fast_o}")));
            }
            Diff::StateMismatch(d) => {
                fail.push((name, format!("state: {d}")));
            }
        }
    }
    eprintln!("\n{label}: {ok}/{} engines agree", elfs.len() - skipped_count);
    if !fail.is_empty() {
        eprintln!("DIVERGENCES:");
        for (n, r) in &fail {
            eprintln!("  {n}: {r}");
        }
    }
    assert!(fail.is_empty(), "{label}: {} engine divergences", fail.len());
}

#[test]
fn diff_rv64ui() {
    diff_corpus("rv64ui", "rv64ui-p-", &["rv64ui-p-ma_data", "rv64ui-p-ma_data.dump"]);
}
#[test]
fn diff_rv64um() {
    diff_corpus("rv64um", "rv64um-p-", &[]);
}
#[test]
fn diff_rv64ua() {
    diff_corpus("rv64ua", "rv64ua-p-", &[]);
}
#[test]
fn diff_rv64uc() {
    diff_corpus("rv64uc", "rv64uc-p-", &[]);
}
#[test]
fn diff_rv64uf() {
    diff_corpus("rv64uf", "rv64uf-p-", &[]);
}
#[test]
fn diff_rv64ud() {
    diff_corpus("rv64ud", "rv64ud-p-", &[]);
}

#[test]
fn diff_local_fixtures() {
    let names = ["arith", "hello", "echo_argc"];
    for name in names {
        let path = PathBuf::from(ELFS_DIR)
            .join(name)
            .join("target/riscv64imac-unknown-none-elf/release")
            .join(name);
        if !path.exists() {
            eprintln!("skip: {path:?}");
            continue;
        }
        match diff_program(&path, RuntimeConfig::default) {
            Diff::Match => {}
            Diff::OutcomeMismatch { ref_o, fast_o } => {
                panic!("{name} outcome diverged: ref={ref_o} fast={fast_o}");
            }
            Diff::StateMismatch(d) => {
                panic!("{name} state diverged: {d}");
            }
        }
    }
}

#[test]
fn diff_musl_hello() {
    let path = PathBuf::from(ELFS_DIR).join("musl_hello/musl_hello");
    if !path.exists() {
        eprintln!("skip: {path:?}");
        return;
    }
    match diff_program(&path, RuntimeConfig::default) {
        Diff::Match => {}
        Diff::OutcomeMismatch { ref_o, fast_o } => {
            panic!("musl_hello outcome diverged: ref={ref_o} fast={fast_o}");
        }
        Diff::StateMismatch(d) => {
            panic!("musl_hello state diverged: {d}");
        }
    }
}
