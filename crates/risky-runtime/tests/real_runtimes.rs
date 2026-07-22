//! M15/M16: run REAL language runtimes (MicroPython, QuickJS) — static RV64
//! Linux binaries cross-compiled with a musl toolchain — under risky, across
//! all three engines. Skips if the binaries aren't built
//! (`elfs/runtimes/build-runtimes.sh`).

use risky_runtime::{Caps, Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn run_guest(bin: &str, mem: usize, engine: Engine, args: &[&str]) -> Option<(RunOutcome, String)> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/runtimes")
        .join(bin);
    if !p.exists() {
        eprintln!("skip: {p:?} not built (run elfs/runtimes/build-runtimes.sh)");
        return None;
    }
    let module = Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap();
    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = mem;
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = engine;
    cfg.limits.instruction_limit = 4_000_000_000;
    cfg.argv = std::iter::once(bin.as_bytes().to_vec())
        .chain(args.iter().map(|s| s.as_bytes().to_vec()))
        .collect();
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run_engine();
    Some((outcome, String::from_utf8_lossy(&rt.syscalls.captured_stdout).into_owned()))
}

#[test]
fn micropython_runs_python_under_all_engines() {
    for engine in [Engine::Reference, Engine::Fast, Engine::Jit] {
        let Some((outcome, out)) =
            run_guest("micropython", 256 << 20, engine, &["-c", "print(6*7); print(sum(range(11)))"])
        else {
            return;
        };
        assert!(matches!(outcome, RunOutcome::Exited(0)), "{engine:?}: {outcome:?}");
        assert_eq!(out.trim(), "42\n55", "{engine:?}");
    }
}

#[test]
fn quickjs_runs_javascript_under_all_engines() {
    for engine in [Engine::Reference, Engine::Fast, Engine::Jit] {
        let Some((outcome, out)) = run_guest(
            "qjs",
            512 << 20,
            engine,
            &["-e", "console.log(6*7, Math.sqrt(16), [1,2,3].reduce((a,b)=>a+b))"],
        ) else {
            return;
        };
        assert!(matches!(outcome, RunOutcome::Exited(0)), "{engine:?}: {outcome:?}");
        assert_eq!(out.trim(), "42 4 6", "{engine:?}");
    }
}
