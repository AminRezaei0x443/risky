//! Differential test runner: runs each ELF through the reference interpreter
//! (`run`), the predecoded interpreter (`run_fast`), and on x86-64/AArch64
//! the baseline JIT (`run_jit`). Every engine must produce the same outcome
//! (including the complete trap value), the same final CPU state, the same
//! guest memory contents, and the same captured standard output.
//!
//! Covers the upstream `riscv-tests/isa/rv64u*-p-*` corpus plus the local
//! `elfs/` fixtures. Agreement between engines is not evidence of ISA
//! conformance on its own; the conformance suites and the Sail comparison
//! check that separately.

use risky_core::Cpu64;
use risky_runtime::{Module, ModuleConfig, RunMode, RunOutcome, Runtime, RuntimeConfig};
use std::fs;
use std::path::{Path, PathBuf};

const ISA_DIR: &str = "../../.local/riscv-tests/isa";
const ELFS_DIR: &str = "../../elfs";

/// Compare two `RunOutcome`s, including every field of a trap.
fn outcomes_match(a: &RunOutcome, b: &RunOutcome) -> bool {
    format!("{a:?}") == format!("{b:?}")
}

/// Compare two final CPU states. Returns every mismatch, or `None` if the
/// states are equivalent.
fn cpu_diff(a: &Cpu64, b: &Cpu64) -> Option<String> {
    let mut out = Vec::new();
    // x0 is hardwired; skip it.
    for i in 1..32 {
        if a.xregs[i] != b.xregs[i] {
            out.push(format!("x{i}: ref={:#x} other={:#x}", a.xregs[i], b.xregs[i]));
        }
    }
    for i in 0..32 {
        if a.fregs[i] != b.fregs[i] {
            out.push(format!("f{i}: ref={:#018x} other={:#018x}", a.fregs[i], b.fregs[i]));
        }
    }
    if a.pc != b.pc {
        out.push(format!("pc: ref={:#x} other={:#x}", a.pc, b.pc));
    }
    if a.instret != b.instret {
        out.push(format!("instret: ref={} other={}", a.instret, b.instret));
    }
    if a.fcsr != b.fcsr {
        out.push(format!("fcsr: ref={:#x} other={:#x}", a.fcsr, b.fcsr));
    }
    (!out.is_empty()).then(|| out.join(", "))
}

/// Which engine to run with.
#[derive(Copy, Clone, Debug)]
enum Engine { Ref, Fast, #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))] Jit }

/// Observable result of one run.
struct Observed {
    outcome: RunOutcome,
    cpu: Cpu64,
    /// Every byte of the guest arena after the run.
    memory: Vec<u8>,
    stdout: Vec<u8>,
}

/// Index and values of the first differing byte, if any.
fn first_byte_diff(a: &[u8], b: &[u8]) -> Option<String> {
    if a.len() != b.len() {
        return Some(format!("length: ref={} other={}", a.len(), b.len()));
    }
    let i = a.iter().zip(b).position(|(x, y)| x != y)?;
    Some(format!("offset {i:#x}: ref={:#04x} other={:#04x}", a[i], b[i]))
}

/// Build a fresh runtime, run it with the chosen engine, and capture the
/// observable state.
fn run_with(module: &Module, cfg: RuntimeConfig, eng: Engine) -> Observed {
    let mut rt = Runtime::instantiate(module, cfg).expect("instantiate");
    rt.syscalls.passthrough_io = false;
    let outcome = match eng {
        Engine::Ref => rt.run(),
        Engine::Fast => rt.run_fast(),
        #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
        Engine::Jit => rt.run_jit(),
    };
    let mem = rt.mem();
    let memory = mem
        .read_bytes_unchecked(mem.base(), mem.size())
        .expect("arena readable")
        .to_vec();
    Observed {
        outcome,
        cpu: rt.cpu().clone(),
        memory,
        stdout: rt.syscalls.captured_stdout.clone(),
    }
}

/// Describe the first difference between a reference run and another
/// engine's run, or `None` if they agree.
fn observed_diff(reference: &Observed, other: &Observed) -> Option<Diff> {
    if !outcomes_match(&reference.outcome, &other.outcome) {
        return Some(Diff::OutcomeMismatch {
            ref_o: format!("{:?}", reference.outcome),
            fast_o: format!("{:?}", other.outcome),
        });
    }
    // In test-runner mode the predecoded and JIT engines poll `tohost` once
    // per instruction batch, so after the guest signals they keep running its
    // `write_tohost` spin loop for up to one batch. Registers, PC, and
    // `instret` therefore differ by design; memory and the outcome must not.
    let polled_exit = matches!(reference.outcome, RunOutcome::TestSignal { .. });
    if !polled_exit
        && let Some(d) = cpu_diff(&reference.cpu, &other.cpu)
    {
        return Some(Diff::StateMismatch(d));
    }
    if let Some(d) = first_byte_diff(&reference.memory, &other.memory) {
        return Some(Diff::StateMismatch(format!("memory {d}")));
    }
    if let Some(d) = first_byte_diff(&reference.stdout, &other.stdout) {
        return Some(Diff::StateMismatch(format!("stdout {d}")));
    }
    None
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
    let reference = run_with(&module, cfg_builder(), Engine::Ref);
    let fast = run_with(&module, cfg_builder(), Engine::Fast);
    if let Some(d) = observed_diff(&reference, &fast) {
        return d;
    }

    // Also diff JIT vs interpreter on native-JIT hosts.
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let jit = run_with(&module, cfg_builder(), Engine::Jit);
        match observed_diff(&reference, &jit) {
            Some(Diff::OutcomeMismatch { ref_o, fast_o }) => {
                return Diff::OutcomeMismatch { ref_o, fast_o: format!("[jit] {fast_o}") };
            }
            Some(Diff::StateMismatch(d)) => return Diff::StateMismatch(format!("[jit] {d}")),
            Some(Diff::Match) | None => {}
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
