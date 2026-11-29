//! `risky`: run an RV64 guest ELF from the command line.
//!
//! ```text
//! risky run <elf> [--engine ref|fast|jit] [--audit] [--mem N] [--instructions N]
//!                 [--mem-base ADDR] [--stack-top ADDR] [--no-stack] [-- guest-args...]
//! risky test <elf> [--tohost NAME] [--mem N] [--instructions N]
//! risky help
//! ```
//!
//! **For trusted local binaries only.** `run` grants
//! `Caps::permissive_legacy()` and forwards guest stdout and stderr to the
//! host. Guests run on `LinuxLike` with an empty virtual filesystem, so they
//! see no host files. The only limit is the instruction count (default
//! 10^9, set with `--instructions`).
//!
//! - `run` uses the reference interpreter unless `--engine` says otherwise.
//!   `--engine jit` needs the `jit` feature and an x86-64 or AArch64 host,
//!   and otherwise silently uses the predecoded interpreter. The guest's
//!   `argv[0]` is the ELF path. `--audit` prints the distinct syscall names
//!   and any capability denials to stderr. Sizes accept `K`, `M`, and `G`
//!   suffixes and addresses a `0x` prefix. Without `--stack-top`, the stack
//!   ends at the top of the guest window (`--mem-base` + `--mem`, default
//!   64 MiB); an explicit `--stack-top` must lie inside the window.
//! - `test` runs a riscv-tests binary with the reference interpreter in
//!   test-runner mode, watching the `tohost` symbol (or `--tohost NAME`).
//!
//! Exit status: the low 8 bits of the guest's exit code, as on Linux, except
//! that a nonzero code whose low 8 bits are 0 (such as 256) gives 1; 134 on a
//! trap; 124 at a limit; 126 on a capability halt; 0 for a passing
//! `test` and 1 for a failing one or an unexpected test signal; 2 for usage,
//! load, or setup errors.

use risky_runtime::{
    Caps, Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig, SyscallAudit,
};
use std::sync::Arc;
use std::time::Instant;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let cmd = Cmd::parse(&argv);
    match cmd {
        Ok(Cmd::Run(opts)) => run_cmd(opts),
        Ok(Cmd::Test(opts)) => test_cmd(opts),
        Ok(Cmd::Help) => {
            print_help();
            ExitCode::SUCCESS
        }
        Err(msg) => {
            eprintln!("risky: {msg}");
            print_help();
            ExitCode::from(2)
        }
    }
}

fn print_help() {
    eprintln!(
        "risky — RISC-V userspace sandbox

Usage:
  risky run <elf>             [--engine ref|fast|jit] [--audit] [--mem N]
                              [--instructions N] [--mem-base ADDR]
                              [--stack-top ADDR] [--no-stack] [-- guest-args...]
                              --engine picks the interpreter/JIT tier
                              (default ref); --audit prints the syscall
                              surface + capability denials after the run.

  risky test <elf>            [--tohost NAME] [--mem N] [--instructions N]
                              Run an riscv-tests-style binary, watching the
                              `tohost` symbol for the exit signal.

  risky help                  Show this help.
"
    );
}

#[derive(Debug)]
enum Cmd {
    Run(RunOpts),
    Test(TestOpts),
    Help,
}

#[derive(Debug, Default)]
struct RunOpts {
    elf: String,
    mem: Option<usize>,
    mem_base: Option<u64>,
    instructions: Option<u64>,
    stack_top: Option<u64>,
    no_stack: bool,
    engine: String,
    audit: bool,
    guest_args: Vec<String>,
}

#[derive(Debug, Default)]
struct TestOpts {
    elf: String,
    tohost_sym: String,
    mem: Option<usize>,
    instructions: Option<u64>,
}

impl Cmd {
    fn parse(argv: &[String]) -> Result<Cmd, String> {
        let mut iter = argv.iter().skip(1);
        let Some(sub) = iter.next() else { return Ok(Cmd::Help) };
        match sub.as_str() {
            "help" | "-h" | "--help" => Ok(Cmd::Help),
            "run" => {
                let mut o = RunOpts::default();
                while let Some(a) = iter.next() {
                    match a.as_str() {
                        "--mem" => o.mem = Some(parse_size(iter.next())?),
                        "--mem-base" => o.mem_base = Some(parse_u64(iter.next())?),
                        "--instructions" => o.instructions = Some(parse_u64(iter.next())?),
                        "--stack-top" => o.stack_top = Some(parse_u64(iter.next())?),
                        "--no-stack" => o.no_stack = true,
                        "--engine" => o.engine = required(iter.next(), "--engine")?,
                        "--audit" => o.audit = true,
                        "--" => {
                            o.guest_args = iter.map(|s| s.clone()).collect();
                            break;
                        }
                        s if !s.starts_with('-') && o.elf.is_empty() => o.elf = s.to_string(),
                        s => return Err(format!("unknown flag: {s}")),
                    }
                }
                if o.elf.is_empty() {
                    return Err("missing ELF path".into());
                }
                Ok(Cmd::Run(o))
            }
            "test" => {
                let mut o = TestOpts {
                    tohost_sym: "tohost".to_string(),
                    ..TestOpts::default()
                };
                while let Some(a) = iter.next() {
                    match a.as_str() {
                        "--tohost" => o.tohost_sym = required(iter.next(), "--tohost")?,
                        "--mem" => o.mem = Some(parse_size(iter.next())?),
                        "--instructions" => o.instructions = Some(parse_u64(iter.next())?),
                        s if !s.starts_with('-') && o.elf.is_empty() => o.elf = s.to_string(),
                        s => return Err(format!("unknown flag: {s}")),
                    }
                }
                if o.elf.is_empty() {
                    return Err("missing ELF path".into());
                }
                Ok(Cmd::Test(o))
            }
            other => Err(format!("unknown subcommand: {other}")),
        }
    }
}

fn run_cmd(opts: RunOpts) -> ExitCode {
    let bytes = match std::fs::read(&opts.elf) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("risky: read {}: {e}", opts.elf);
            return ExitCode::from(2);
        }
    };
    let module = match Module::from_elf(bytes, &ModuleConfig::new()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("risky: load: {e}");
            return ExitCode::from(2);
        }
    };
    let mut cfg = RuntimeConfig::default();
    match memory_layout(&cfg, opts.mem, opts.mem_base, opts.stack_top) {
        Ok((size, base, top)) => {
            cfg.mem_size = size;
            cfg.mem_base = base;
            cfg.stack_top = top;
        }
        Err(e) => {
            eprintln!("risky: {e}");
            return ExitCode::from(2);
        }
    }
    if let Some(i) = opts.instructions { cfg.limits.instruction_limit = i; }
    if opts.no_stack { cfg.linux_stack = false; }
    // The CLI runs trusted local binaries — grant permissive caps so the
    // default-deny doesn't block their syscalls / host_alloc.
    cfg.caps = Caps::permissive_legacy();
    let audit = opts.audit.then(|| Arc::new(SyscallAudit::new()));
    if let Some(a) = &audit {
        cfg.tracer = Some(a.clone());
    }
    let eng = if opts.engine.is_empty() { "ref" } else { opts.engine.as_str() };
    cfg.engine = match eng {
        "ref" => Engine::Reference,
        "fast" => Engine::Fast,
        "jit" => Engine::Jit,
        other => {
            eprintln!("risky: unknown --engine {other} (ref|fast|jit)");
            return ExitCode::from(2);
        }
    };
    // argv[0] = program path, plus any -- args after.
    cfg.argv = std::iter::once(opts.elf.as_bytes().to_vec())
        .chain(opts.guest_args.iter().map(|s| s.as_bytes().to_vec()))
        .collect();

    let mut rt = match Runtime::instantiate(&module, cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("risky: instantiate: {e}");
            return ExitCode::from(2);
        }
    };
    let t0 = Instant::now();
    let outcome = rt.run_engine();
    let secs = t0.elapsed().as_secs_f64();
    let instret = rt.cpu().instret;
    let mips = if secs > 0.0 { (instret as f64 / 1e6) / secs } else { 0.0 };
    eprintln!(
        "risky: [{eng}] {instret} instr in {:.3} ms ({:.1} MIPS)",
        secs * 1e3,
        mips,
    );
    if let Some(a) = &audit {
        eprintln!("risky: syscalls: {:?}", a.distinct_names());
        let d = a.denials();
        if !d.is_empty() {
            eprintln!("risky: cap denials: {d:?}");
        }
    }
    report(outcome, instret)
}

fn test_cmd(opts: TestOpts) -> ExitCode {
    let bytes = match std::fs::read(&opts.elf) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("risky: read {}: {e}", opts.elf);
            return ExitCode::from(2);
        }
    };
    let module = match Module::from_elf(bytes, &ModuleConfig::new()) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("risky: load: {e}");
            return ExitCode::from(2);
        }
    };
    let Some(tohost) = module.symbol(&opts.tohost_sym) else {
        eprintln!(
            "risky: test ELF has no `{}` symbol — not a riscv-tests style binary?",
            opts.tohost_sym
        );
        return ExitCode::from(2);
    };

    let mut cfg = RuntimeConfig::default();
    if let Some(m) = opts.mem { cfg.mem_size = m; }
    if let Some(i) = opts.instructions { cfg.limits.instruction_limit = i; }
    cfg.linux_stack = false;
    cfg.mode = risky_runtime::RunMode::TestRunner { tohost_addr: tohost };

    let mut rt = match Runtime::instantiate(&module, cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("risky: instantiate: {e}");
            return ExitCode::from(2);
        }
    };
    let outcome = rt.run();
    let instret = rt.cpu().instret;
    match &outcome {
        RunOutcome::TestSignal { raw } => {
            if *raw == 1 {
                println!("PASS  ({} instr)", instret);
                ExitCode::SUCCESS
            } else {
                let code = raw >> 1;
                println!("FAIL  code={code} raw={raw:#x}  ({} instr)", instret);
                ExitCode::from(1)
            }
        }
        _ => report(outcome, instret),
    }
}

fn report(outcome: RunOutcome, instret: u64) -> ExitCode {
    match outcome {
        RunOutcome::Exited(code) => {
            eprintln!("risky: exited {code} ({instret} instr)");
            ExitCode::from(exit_status(code))
        }
        RunOutcome::Trapped(t) => {
            eprintln!("risky: trap {t:?} ({instret} instr)");
            ExitCode::from(134) // SIGABRT-ish
        }
        RunOutcome::LimitReached(s) => {
            eprintln!("risky: limit reached: {s} ({instret} instr)");
            ExitCode::from(124) // timeout-ish
        }
        RunOutcome::TestSignal { raw } => {
            eprintln!("risky: test signal {raw:#x} ({instret} instr)");
            ExitCode::from(1)
        }
        RunOutcome::Halted(reason) => {
            eprintln!("risky: halted by capability policy: {reason} ({instret} instr)");
            ExitCode::from(126)
        }
    }
}

/// Host exit status for a guest exit code: the low 8 bits, as on Linux, except
/// that a nonzero code whose low 8 bits are 0 (such as 256) maps to 1, so a
/// failing guest never reports success.
fn exit_status(code: i32) -> u8 {
    let low = (code & 0xff) as u8;
    if low == 0 && code != 0 { 1 } else { low }
}

/// Resolve `(mem_size, mem_base, stack_top)` from the `run` flags. Without
/// `--stack-top`, the stack ends at the top of the window,
/// `mem_base + mem_size`. An explicit `--stack-top` must lie inside
/// `(mem_base, mem_base + mem_size]`.
fn memory_layout(
    defaults: &RuntimeConfig,
    mem: Option<usize>,
    mem_base: Option<u64>,
    stack_top: Option<u64>,
) -> Result<(usize, u64, u64), String> {
    let size = mem.unwrap_or(defaults.mem_size);
    let base = mem_base.unwrap_or(defaults.mem_base);
    if size == 0 {
        return Err("--mem must be greater than 0".into());
    }
    let end = u64::try_from(size)
        .ok()
        .and_then(|size| base.checked_add(size))
        .ok_or_else(|| format!("--mem-base {base:#x} + --mem {size:#x} overflows the address space"))?;
    let top = stack_top.unwrap_or(end);
    if top <= base || top > end {
        return Err(format!(
            "--stack-top {top:#x} is outside the guest memory window ({base:#x}, {end:#x}]"
        ));
    }
    Ok((size, base, top))
}

fn required(v: Option<&String>, name: &str) -> Result<String, String> {
    v.cloned().ok_or_else(|| format!("{name} requires a value"))
}

fn parse_u64(v: Option<&String>) -> Result<u64, String> {
    let s = v.ok_or_else(|| "missing value".to_string())?;
    let s = s.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| e.to_string())
    } else {
        s.parse::<u64>().map_err(|e| e.to_string())
    }
}

fn parse_size(v: Option<&String>) -> Result<usize, String> {
    let s = v.ok_or_else(|| "missing value".to_string())?;
    let s = s.trim();
    let (mult, body) = if let Some(b) = s.strip_suffix(['K', 'k']) {
        (1024usize, b)
    } else if let Some(b) = s.strip_suffix(['M', 'm']) {
        (1024 * 1024, b)
    } else if let Some(b) = s.strip_suffix(['G', 'g']) {
        (1024 * 1024 * 1024, b)
    } else {
        (1, s)
    };
    let n: usize = body.parse().map_err(|e: std::num::ParseIntError| e.to_string())?;
    n.checked_mul(mult).ok_or_else(|| format!("size {s} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_status_never_reports_success_for_a_nonzero_code() {
        assert_eq!(exit_status(0), 0);
        assert_eq!(exit_status(3), 3);
        assert_eq!(exit_status(255), 255);
        assert_eq!(exit_status(-1), 255);
        assert_eq!(exit_status(257), 1);
        // Previously these all exited 0.
        assert_eq!(exit_status(256), 1);
        assert_eq!(exit_status(-256), 1);
        assert_eq!(exit_status(i32::MIN), 1);
    }

    #[test]
    fn stack_follows_the_memory_window() {
        let d = RuntimeConfig::default();
        // Previously `--mem 16M` kept the 64 MiB default stack top.
        assert_eq!(memory_layout(&d, Some(16 << 20), None, None), Ok((16 << 20, 0, 16 << 20)));
        assert_eq!(
            memory_layout(&d, Some(1 << 20), Some(0x8000_0000), None),
            Ok((1 << 20, 0x8000_0000, 0x8010_0000))
        );
        assert_eq!(memory_layout(&d, None, None, Some(0x1000)), Ok((d.mem_size, 0, 0x1000)));
    }

    #[test]
    fn invalid_layouts_are_rejected() {
        let d = RuntimeConfig::default();
        assert!(memory_layout(&d, Some(16 << 20), None, Some(64 << 20)).is_err());
        assert!(memory_layout(&d, Some(1 << 20), Some(0x1000), Some(0x1000)).is_err());
        assert!(memory_layout(&d, Some(0), None, None).is_err());
        assert!(memory_layout(&d, Some(1 << 20), Some(u64::MAX), None).is_err());
        assert!(parse_size(Some(&"99999999999999999999G".to_string())).is_err());
        assert!(parse_size(Some(&format!("{}G", usize::MAX / 1024))).is_err());
    }
}
