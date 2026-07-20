//! `risky` CLI. M0: load an ELF and run it under the reference interpreter.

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
    if let Some(m) = opts.mem { cfg.mem_size = m; }
    if let Some(b) = opts.mem_base { cfg.mem_base = b; }
    if let Some(i) = opts.instructions { cfg.limits.instruction_limit = i; }
    if let Some(s) = opts.stack_top { cfg.stack_top = s; }
    if opts.no_stack { cfg.linux_stack = false; }
    // The CLI runs trusted local binaries — grant permissive caps so the M13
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
            if code >= 0 && code <= 255 {
                ExitCode::from(code as u8)
            } else {
                ExitCode::SUCCESS
            }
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
    Ok(n * mult)
}
