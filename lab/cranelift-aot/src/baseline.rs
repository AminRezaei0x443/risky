//! Baseline runner: execute the SAME kernel ELF under risky's reference,
//! fast, and JIT engines, so the AOT numbers have an apples-to-apples
//! comparison on identical guest instructions.
//!
//! Usage: `baseline <ref|fast|jit> <kernel.elf>`

use std::sync::Arc;
use std::time::Instant;

use risky_runtime::{Caps, Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use risky_syscall::LinuxLike;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: baseline <ref|fast|jit> <kernel.elf>");
        std::process::exit(2);
    }
    let engine = match args[1].as_str() {
        "ref" => Engine::Reference,
        "fast" => Engine::Fast,
        "jit" => Engine::Jit,
        e => {
            eprintln!("unknown engine {e}");
            std::process::exit(2);
        }
    };
    #[cfg(feature = "cranelift")]
    risky_jit::trace::reset_stats();
    let bytes = std::fs::read(&args[2]).expect("read elf");
    let module = Arc::new(Module::from_elf(bytes, &ModuleConfig::new()).unwrap());

    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 128 * 1024 * 1024;
    cfg.stack_top = cfg.mem_size as u64;
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = engine;
    cfg.limits.instruction_limit = 0;
    cfg.argv = vec![args[2].as_bytes().to_vec()];

    let mut rt = Runtime::instantiate_with(&module, cfg, LinuxLike::new()).unwrap();
    let t0 = Instant::now();
    let outcome = rt.run_engine();
    let wall = t0.elapsed().as_secs_f64();
    let instret = rt.cpu().instret;
    let a0 = rt.cpu().xregs[10] as i64;
    let mips = (instret as f64 / wall) / 1e6;
    let ok = matches!(outcome, RunOutcome::Exited(_));
    #[cfg(feature = "cranelift")]
    let region = {
        let stats = risky_jit::trace::stats();
        format!(
            " region_installed={} region_entries={} region_retired={} region_memory_exits={} region_hoisted_bases={} region_hoisted_accesses={}",
            stats.installed,
            stats.entries,
            stats.retired_in_traces,
            stats.memory_exits,
            stats.hoisted_memory_bases,
            stats.hoisted_memory_accesses
        )
    };
    #[cfg(not(feature = "cranelift"))]
    let region = String::new();
    println!(
        "RESULT backend={} run_ms={:.1} retired={} mips={:.1} a0={} ok={}{}",
        args[1],
        wall * 1e3,
        instret,
        mips,
        a0,
        ok,
        region
    );
}
