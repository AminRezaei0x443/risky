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

use risky_runtime::{Caps, Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use risky_syscall::vfs_v2::{HostDirFs, MountTable};
use risky_syscall::LinuxLike;

fn main() {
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

    let base = "/root/invariant/risky/elfs/cpython";
    let bin = format!("{base}/python-rv64");
    let lib = format!("{base}/.src/Python-3.12.3/Lib");
    let module = Arc::new(
        Module::from_elf(std::fs::read(&bin).expect("cpython not built"), &ModuleConfig::new())
            .unwrap(),
    );

    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 2 * 1024 * 1024 * 1024;
    cfg.stack_top = cfg.mem_size as u64;
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = engine;
    cfg.limits.instruction_limit = 0; // unlimited (trusted bench)
    cfg.argv = ["/py/bin/python3", "-S", "-c", code]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
    cfg.envp = vec![b"PYTHONHOME=/py".to_vec(), b"PYTHONDONTWRITEBYTECODE=1".to_vec()];

    let handler = LinuxLike::new()
        .with_vfs(MountTable::new().mount("/py/lib/python3.12", HostDirFs::new(&lib).unwrap()));
    let mut rt = Runtime::instantiate_with(&module, cfg, handler).unwrap();
    rt.syscalls.passthrough_io = false;

    let t0 = Instant::now();
    let outcome = rt.run_engine();
    let wall = t0.elapsed().as_secs_f64();
    let instret = rt.cpu().instret;
    let mips = (instret as f64 / wall) / 1e6;
    let out = String::from_utf8_lossy(&rt.syscalls.captured_stdout);
    let out1 = out.lines().next().unwrap_or("");
    let ok = matches!(outcome, RunOutcome::Exited(0));
    // With `--features cranelift`, report how many JIT IR blocks the
    // Cranelift tier actually compiled vs total (the rest bail to the
    // stack-slot backend — CPython's hot loop is memory-op-heavy).
    #[cfg(feature = "cranelift")]
    let clif = {
        let (hit, seen) = risky_jit::cranelift_backend::coverage();
        let pct = if seen > 0 { hit as f64 / seen as f64 * 100.0 } else { 0.0 };
        format!(" clif_blocks={hit}/{seen} ({pct:.1}%)")
    };
    #[cfg(not(feature = "cranelift"))]
    let clif = String::new();
    println!(
        "RESULT engine={} wall_ms={:.1} instr={} mips={:.1} ok={} out={:?}{}",
        args[1], wall * 1e3, instret, mips, ok, out1, clif
    );
}
