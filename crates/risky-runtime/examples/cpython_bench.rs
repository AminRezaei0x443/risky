//! CPython benchmark harness: run a Python workload under risky on a
//! chosen engine, report wall time + retired instructions + MIPS.
//!
//! Usage:
//!   cargo run --release -p risky-runtime --example cpython_bench -- \
//!       <ref|fast|jit> "<python code>"
//!
//! The CPython binary + stdlib come from `elfs/cpython/`.

use std::sync::Arc;
use std::time::Instant;

use risky_runtime::{
    Caps, Engine, JitEdgeProfiler, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig,
};
use risky_syscall::LinuxLike;
use risky_syscall::vfs_v2::{HostDirFs, MountTable};

fn main() {
    let started_total = Instant::now();
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: cpython_bench <ref|fast|jit> <python-code>");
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
    let code = &args[2];
    #[cfg(feature = "cranelift")]
    risky_jit::trace::reset_stats();

    let base = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../elfs/cpython");
    let bin = base.join("python-rv64");
    let lib = base.join(".src/Python-3.12.3/Lib");
    let started_load = Instant::now();
    let module_config = ModuleConfig::new();
    #[cfg(all(feature = "cranelift", target_arch = "x86_64"))]
    let module_config = {
        let config = if let Some(path) = std::env::var_os("RISKY_AOT_IMAGE") {
            module_config.with_aot_image(path)
        } else {
            module_config
        };
        let minimum = std::env::var("RISKY_AOT_MIN_INSTRS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        config.with_aot_min_guest_instructions(minimum)
    };
    let module = Arc::new(
        Module::from_elf(
            std::fs::read(&bin).expect("cpython not built"),
            &module_config,
        )
        .unwrap(),
    );
    let load_ms = started_load.elapsed().as_secs_f64() * 1e3;

    // The competitor matrix uses CPython's compiled-in /usr/local prefix and
    // an uncompressed python312.zip. That keeps risky and libriscv on the
    // same guest bootstrap path. The default /py layout remains convenient
    // for normal local runs and the M25 correctness tests.
    let system_prefix = std::env::var_os("RISKY_CPYTHON_SYSTEM_PREFIX").is_some();
    let (argv0, envp, mount_guest, mount_host) = if system_prefix {
        (
            "/usr/local/bin/python3.12",
            vec![b"PYTHONDONTWRITEBYTECODE=1".to_vec()],
            "/usr/local/lib",
            std::path::PathBuf::from("/usr/local/lib"),
        )
    } else {
        (
            "/py/bin/python3",
            vec![
                b"PYTHONHOME=/py".to_vec(),
                b"PYTHONDONTWRITEBYTECODE=1".to_vec(),
            ],
            "/py/lib/python3.12",
            lib,
        )
    };

    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 2 * 1024 * 1024 * 1024;
    cfg.stack_top = cfg.mem_size as u64;
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = engine;
    cfg.limits.instruction_limit = std::env::var("RISKY_INSTRUCTION_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0); // unlimited unless a limit experiment requests fuel
    cfg.argv = [argv0, "-S", "-c", code]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
    cfg.envp = envp;
    let edge_profiler =
        std::env::var_os("RISKY_JIT_EDGE_PROFILE").map(|_| Arc::new(JitEdgeProfiler::default()));
    if let Some(profiler) = &edge_profiler {
        cfg.tracer = Some(profiler.clone());
    }

    let handler = LinuxLike::new()
        .with_vfs(MountTable::new().mount(mount_guest, HostDirFs::new(&mount_host).unwrap()));
    let started_instantiate = Instant::now();
    let mut rt = Runtime::instantiate_with(&module, cfg, handler).unwrap();
    rt.syscalls.passthrough_io = false;
    let instantiate_ms = started_instantiate.elapsed().as_secs_f64() * 1e3;

    let t0 = Instant::now();
    let outcome = rt.run_engine();
    let wall = t0.elapsed().as_secs_f64();
    let instret = rt.cpu().instret;
    let mips = (instret as f64 / wall) / 1e6;
    let out = String::from_utf8_lossy(&rt.syscalls.captured_stdout);
    let out1 = out.lines().next().unwrap_or("");
    let ok = matches!(outcome, RunOutcome::Exited(0));
    let total_ms = started_total.elapsed().as_secs_f64() * 1e3;
    // With `--features cranelift`, report how many JIT IR blocks the
    // Cranelift tier actually compiled vs total (the rest bail to the
    // stack-slot backend — CPython's hot loop is memory-op-heavy).
    #[cfg(feature = "cranelift")]
    let clif = {
        let (hit, seen) = risky_jit::cranelift_backend::coverage();
        let trace = risky_jit::trace::stats();
        let pct = if seen > 0 {
            hit as f64 / seen as f64 * 100.0
        } else {
            0.0
        };
        format!(
            " clif_blocks={hit}/{seen} ({pct:.1}%) aot_mapped_pcs={} aot_entries={} aot_retired={} trace_attempts={} trace_failures={} trace_installed={} trace_entries={} trace_budget={} trace_branch={} trace_indirect={} trace_memory={} trace_low_value={} trace_deopt={} trace_retired={} trace_total_ms={:.1} trace_compile_ms={:.1} trace_blocks={} trace_instrs={} trace_bytes={} trace_bg_queued={} trace_bg_ready={} trace_cache_hits={} trace_cache_writes={} trace_hoisted_bases={} trace_hoisted_accesses={}",
            module.aot_mapped_pcs(),
            rt.aot_entries(),
            rt.aot_retired(),
            trace.record_attempts,
            trace.record_failures,
            trace.installed,
            trace.entries,
            trace.budget_exits,
            trace.branch_exits,
            trace.indirect_exits,
            trace.memory_exits,
            trace.low_value_exits,
            trace.deoptimized,
            trace.retired_in_traces,
            trace.record_and_compile_ns as f64 / 1e6,
            trace.compile_ns as f64 / 1e6,
            trace.compiled_blocks,
            trace.compiled_instrs,
            trace.compiled_bytes,
            trace.background_queued,
            trace.background_ready,
            trace.persistent_hits,
            trace.persistent_writes,
            trace.hoisted_memory_bases,
            trace.hoisted_memory_accesses,
        )
    };
    #[cfg(not(feature = "cranelift"))]
    let clif = String::new();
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
    let label = std::env::var("RISKY_BENCH_LABEL").unwrap_or_else(|_| args[1].clone());
    println!(
        "RESULT engine={label} load_ms={load_ms:.1} instantiate_ms={instantiate_ms:.1} wall_ms={:.1} total_ms={total_ms:.1} instr={instret} mips={mips:.1} ok={ok} outcome={outcome:?} out={out1:?}{clif}{ibc}{edge_profile}",
        wall * 1e3
    );
}
