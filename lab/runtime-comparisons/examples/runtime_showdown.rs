//! Cross-engine harness for REAL language-runtime workloads.
//!
//! Runs one guest ELF (MicroPython, QuickJS, …) with arguments under a
//! chosen engine and prints one machine-readable result line:
//!
//! ```console
//! $ cargo run --release --manifest-path lab/runtime-comparisons/Cargo.toml --example runtime_showdown -- \
//!       risky-jit elfs/runtimes/micropython 268435456 -c "print(6*7)"
//! RESULT engine=risky-jit wall_ms=1.98 instr=74013 exit=ok out="42"
//! ```
//!
//! Engines: `risky-ref` | `risky-fast` | `risky-jit` | `libriscv` |
//! `ckb-interp` | `ckb-asm`.
//!
//! libriscv runs with its native Linux syscall emulation, using its threaded
//! interpreter, or binary translation when built with the
//! `libriscv-binary-translation` feature. Its RESULT line names the mode. ckb-vm is built
//! with `ISA_IMC | A | B` — it has **no F/D extension**, so hard-float
//! RV64GC binaries are expected to fail there; the harness reports the
//! failure instead of panicking (that datapoint is the point).
//!
//! Wall time covers execution only (module/machine construction is
//! excluded); guest stdout is captured (risky) or passed through
//! (libriscv) — workloads should print a short check line.

use std::{sync::Arc, time::Instant};

use risky_runtime::{
    Caps, Engine, JitEdgeProfiler, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig,
};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        eprintln!(
            "usage: runtime_showdown <engine> <elf> <mem-bytes> [guest-args...]\n\
             engines: risky-ref|risky-fast|risky-jit|libriscv|ckb-interp|ckb-asm"
        );
        std::process::exit(2);
    }
    let engine = args[1].as_str();
    let elf_path = &args[2];
    let mem: usize = args[3].parse().expect("mem-bytes");
    let guest_args: Vec<&str> = args[4..].iter().map(String::as_str).collect();
    let elf = std::fs::read(elf_path).expect("read elf");
    let prog_name = elf_path.rsplit('/').next().unwrap_or("prog");

    match engine {
        "risky-ref" | "risky-fast" | "risky-jit" => {
            run_risky(engine, &elf, prog_name, mem, &guest_args);
        }
        "libriscv" => run_libriscv(&elf, prog_name, mem, &guest_args),
        "ckb-interp" | "ckb-asm" => run_ckb(engine, &elf, prog_name, &guest_args),
        other => {
            eprintln!("unknown engine {other}");
            std::process::exit(2);
        }
    }
}

fn run_risky(engine: &str, elf: &[u8], prog: &str, mem: usize, guest_args: &[&str]) {
    let module = Module::from_elf(elf.to_vec(), &ModuleConfig::new()).expect("parse elf");
    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = mem;
    cfg.stack_top = mem as u64;
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = match engine {
        "risky-ref" => Engine::Reference,
        "risky-fast" => Engine::Fast,
        _ => Engine::Jit,
    };
    cfg.limits.instruction_limit = 0; // unlimited — workloads are trusted fixtures
    cfg.argv = std::iter::once(prog.as_bytes().to_vec())
        .chain(guest_args.iter().map(|s| s.as_bytes().to_vec()))
        .collect();
    let edge_profiler =
        std::env::var_os("RISKY_JIT_EDGE_PROFILE").map(|_| Arc::new(JitEdgeProfiler::default()));
    if let Some(profiler) = &edge_profiler {
        cfg.tracer = Some(profiler.clone());
    }
    let mut rt = Runtime::instantiate(&module, cfg).expect("instantiate");
    rt.syscalls.passthrough_io = false;

    let t0 = Instant::now();
    let outcome = rt.run_engine();
    let wall = t0.elapsed().as_secs_f64() * 1e3;

    let out = String::from_utf8_lossy(&rt.syscalls.captured_stdout);
    let out = out.lines().next().unwrap_or("").to_string();
    let ibc = if std::env::var_os("RISKY_JIT_IBC_STATS").is_some() {
        format!(
            " ibc_hits={} ibc_misses={} ibc_budget_exits={}",
            rt.cpu().jit_ibc_hits,
            rt.cpu().jit_ibc_misses,
            rt.cpu().jit_ibc_budget_exits,
        )
    } else {
        String::new()
    };
    let edge_profile = edge_profiler.as_ref().map_or_else(String::new, |profiler| {
        let snapshot = profiler.snapshot();
        let top = snapshot
            .iter()
            .take(5)
            .map(|edge| format!("{:#x}->{:#x}:{}", edge.from, edge.to, edge.samples))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            " edge_samples={} edge_unique={} edge_top={top}",
            profiler.total_samples(),
            snapshot.len()
        )
    });
    #[cfg(feature = "cranelift")]
    let trace = {
        let stats = risky_jit::trace::stats();
        format!(
            " trace_attempts={} trace_failures={} trace_installed={} trace_entries={} trace_retired={} trace_total_ms={:.1} trace_bg_queued={} trace_bg_ready={} trace_cache_hits={} trace_cache_writes={}",
            stats.record_attempts,
            stats.record_failures,
            stats.installed,
            stats.entries,
            stats.retired_in_traces,
            stats.record_and_compile_ns as f64 / 1e6,
            stats.background_queued,
            stats.background_ready,
            stats.persistent_hits,
            stats.persistent_writes,
        )
    };
    #[cfg(not(feature = "cranelift"))]
    let trace = String::new();
    let (status, extra) = match outcome {
        RunOutcome::Exited(0) => ("ok".to_string(), String::new()),
        other => ("fail".to_string(), format!(" outcome={other:?}")),
    };
    println!(
        "RESULT engine={engine} wall_ms={wall:.1} instr={} exit={status} out=\"{out}\"{extra}{ibc}{edge_profile}{trace}",
        rt.cpu().instret
    );
}

/// libriscv's execution mode, fixed when it is built.
const LIBRISCV: &str = if cfg!(feature = "libriscv-binary-translation") {
    "libriscv-bintr"
} else {
    "libriscv-interp"
};

fn run_libriscv(elf: &[u8], prog: &str, mem: usize, guest_args: &[&str]) {
    use libriscv::{Machine, Options, SyscallRegistry};
    let options = Options::builder()
        .max_memory(mem as u64)
        .args(std::iter::once(prog).chain(guest_args.iter().copied()))
        .build()
        .expect("libriscv options");
    let registry = SyscallRegistry::empty();
    let t_new = Instant::now();
    eprintln!("[showdown] libriscv Machine::new…");
    let mut machine = match Machine::new(elf, options, &registry) {
        Ok(m) => m,
        Err(e) => {
            println!(
                "RESULT engine={LIBRISCV} wall_ms=0 instr=0 exit=fail out=\"\" error=\"new: {e}\""
            );
            return;
        }
    };
    eprintln!(
        "[showdown] Machine::new took {:.1} ms",
        t_new.elapsed().as_secs_f64() * 1e3
    );
    // INSTR_LIMIT (env) bounds the run so a hung guest terminates with
    // a readable instruction count instead of spinning forever.
    let limit: u64 = std::env::var("INSTR_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(u64::MAX);
    let t0 = Instant::now();
    let run = machine.run(limit);
    let wall = t0.elapsed().as_secs_f64() * 1e3;
    let instr = machine.instruction_counter();
    match run {
        Ok(()) => {
            let rv = machine.return_value();
            let status = if rv == 0 { "ok" } else { "fail" };
            println!(
                "RESULT engine={LIBRISCV} wall_ms={wall:.1} instr={instr} exit={status} out=\"(host stdout)\" ret={rv}"
            );
        }
        Err(e) => {
            println!(
                "RESULT engine={LIBRISCV} wall_ms={wall:.1} instr={instr} exit=fail out=\"\" error=\"run: {e}\""
            );
        }
    }
}

fn run_ckb(engine: &str, elf: &[u8], prog: &str, guest_args: &[&str]) {
    // ckb-vm has no F/D extension; hard-float RV64GC binaries are
    // expected to fail. Catch and report rather than panic.
    let elf = elf.to_vec();
    let prog = prog.to_string();
    let guest_args: Vec<String> = guest_args.iter().map(|s| s.to_string()).collect();
    let eng = engine.to_string();
    let result = std::panic::catch_unwind(move || {
        let t0 = Instant::now();
        let exit = if eng == "ckb-asm" {
            ckb_run_asm(&elf, &prog, &guest_args)
        } else {
            ckb_run_interp(&elf, &prog, &guest_args)
        };
        (t0.elapsed().as_secs_f64() * 1e3, exit)
    });
    match result {
        Ok((wall, Ok(code))) => {
            let status = if code == 0 { "ok" } else { "fail" };
            println!(
                "RESULT engine={engine} wall_ms={wall:.1} instr=? exit={status} out=\"(host stdout)\" ret={code}"
            );
        }
        Ok((wall, Err(e))) => {
            println!(
                "RESULT engine={engine} wall_ms={wall:.1} instr=? exit=fail out=\"\" error=\"{e}\""
            );
        }
        Err(_) => {
            println!(
                "RESULT engine={engine} wall_ms=0 instr=? exit=fail out=\"\" error=\"panicked\""
            );
        }
    }
}

fn ckb_args(prog: &str, guest_args: &[String]) -> Vec<Result<ckb_vm::Bytes, ckb_vm::error::Error>> {
    std::iter::once(prog.as_bytes().to_vec())
        .chain(guest_args.iter().map(|s| s.as_bytes().to_vec()))
        .map(|v| Ok(ckb_vm::Bytes::from(v)))
        .collect()
}

fn ckb_run_interp(elf: &[u8], prog: &str, guest_args: &[String]) -> Result<i32, String> {
    use ckb_vm::{
        DefaultCoreMachine, DefaultMachineBuilder, ISA_A, ISA_B, ISA_IMC, SparseMemory,
        SupportMachine, machine::VERSION2,
    };
    let core: DefaultCoreMachine<u64, SparseMemory<u64>> =
        <DefaultCoreMachine<u64, SparseMemory<u64>> as SupportMachine>::new(
            ISA_IMC | ISA_A | ISA_B,
            VERSION2,
            u64::MAX,
        );
    let mut machine = DefaultMachineBuilder::new(core).build();
    let bytes = ckb_vm::Bytes::copy_from_slice(elf);
    machine
        .load_program(&bytes, ckb_args(prog, guest_args).into_iter())
        .map_err(|e| format!("load: {e:?}"))?;
    machine
        .run()
        .map(i32::from)
        .map_err(|e| format!("run: {e:?}"))
}

fn ckb_run_asm(elf: &[u8], prog: &str, guest_args: &[String]) -> Result<i32, String> {
    use ckb_vm::{
        DefaultMachineRunner, ISA_A, ISA_B, ISA_IMC, SupportMachine,
        machine::{
            VERSION2,
            asm::{AsmCoreMachine, AsmMachine},
        },
    };
    let core =
        <Box<AsmCoreMachine> as SupportMachine>::new(ISA_IMC | ISA_A | ISA_B, VERSION2, u64::MAX);
    let machine = ckb_vm::DefaultMachineBuilder::new(core).build();
    let mut asm = AsmMachine::new(machine);
    let bytes = ckb_vm::Bytes::copy_from_slice(elf);
    asm.load_program(&bytes, ckb_args(prog, guest_args).into_iter())
        .map_err(|e| format!("load: {e:?}"))?;
    asm.run().map(i32::from).map_err(|e| format!("run: {e:?}"))
}
