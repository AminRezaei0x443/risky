//! M25.1 — real CPython interpreted under risky.
//!
//! Runs a **static RV64 CPython** (cross-built by `elfs/cpython/build.sh`)
//! under risky, with its stdlib mounted via the M18 `HostDirFs` VFS.
//! Skips cleanly if the binary isn't built. This is the moonshot's first
//! rung: a real, upstream Python interpreter (not MicroPython) running
//! sandboxed on risky and producing the same output as host CPython.

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{Caps, Engine, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
use risky_syscall::LinuxLike;
use risky_syscall::vfs_v2::{HostDirFs, MountTable};

fn cpython() -> Option<(Arc<Module>, PathBuf)> {
    let bin = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../elfs/cpython/python-rv64");
    let lib =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../elfs/cpython/.src/Python-3.12.3/Lib");
    if !bin.exists() || !lib.exists() {
        assert!(
            std::env::var_os("RISKY_REQUIRE_GUESTS").is_none(),
            "required CPython fixture is missing; run elfs/cpython/build.sh"
        );
        eprintln!("skip: CPython not built (run elfs/cpython/build.sh)");
        return None;
    }
    let m = Module::from_elf(std::fs::read(&bin).unwrap(), &ModuleConfig::new()).unwrap();
    Some((Arc::new(m), lib))
}

/// Run `python -c <code>` under risky on `engine`; return captured stdout.
fn run_python(engine: Engine, code: &str) -> Option<(RunOutcome, String)> {
    let (module, lib) = cpython()?;

    // Mount a prefix whose lib/python3.12 IS the CPython Lib dir, so the
    // guest finds `encodings` etc. via PYTHONHOME=/py.
    let mount = lib.clone();

    let mut cfg = RuntimeConfig::default();
    cfg.mem_size = 2 * 1024 * 1024 * 1024; // CPython path config allocates
    cfg.stack_top = cfg.mem_size as u64;
    cfg.caps = Caps::permissive_legacy();
    cfg.engine = engine;
    cfg.limits.instruction_limit = 20_000_000_000; // startup is heavy
    // No `-I` (isolated ignores PYTHONHOME); `-S` skips site.py.
    cfg.argv = ["/py/bin/python3", "-S", "-c", code]
        .iter()
        .map(|s| s.as_bytes().to_vec())
        .collect();
    cfg.envp = vec![
        b"PYTHONHOME=/py".to_vec(),
        b"PYTHONDONTWRITEBYTECODE=1".to_vec(),
        b"PYTHONUNBUFFERED=1".to_vec(),
    ];

    let handler = LinuxLike::new()
        .with_vfs(MountTable::new().mount("/py/lib/python3.12", HostDirFs::new(&mount).unwrap()));
    let mut rt = Runtime::instantiate_with(&module, cfg, handler).unwrap();
    rt.syscalls.passthrough_io = false;
    let outcome = rt.run_engine();
    let out = String::from_utf8_lossy(&rt.syscalls.captured_stdout).into_owned();
    Some((outcome, out))
}

#[test]
fn cpython_runs_arithmetic_under_risky() {
    let Some((outcome, out)) = run_python(Engine::best(), "print(6*7)") else {
        return;
    };
    eprintln!("outcome={outcome:?} out={out:?}");
    assert!(
        matches!(outcome, RunOutcome::Exited(0)),
        "python should exit 0, got {outcome:?}"
    );
    assert_eq!(out.trim(), "42");
}

#[test]
fn cpython_runs_a_real_script_under_risky() {
    // Exercises the real object model: comprehension, sorted, sum, str ops.
    let code = "\
data = [(i*2654435761) % 1000 for i in range(200)]\n\
print(sum(sorted(data)[:10]))\n\
print('-'.join(str(x) for x in range(5)))";
    let Some((outcome, out)) = run_python(Engine::best(), code) else {
        return;
    };
    eprintln!("outcome={outcome:?} out={out:?}");
    assert!(matches!(outcome, RunOutcome::Exited(0)), "got {outcome:?}");
    // Compare to host CPython computing the same thing.
    let expect_first: u64 = {
        let mut v: Vec<u64> = (0..200u64)
            .map(|i| (i.wrapping_mul(2654435761)) % 1000)
            .collect();
        v.sort_unstable();
        v[..10].iter().sum()
    };
    let mut lines = out.lines();
    assert_eq!(
        lines.next().unwrap().trim().parse::<u64>().unwrap(),
        expect_first
    );
    assert_eq!(lines.next().unwrap().trim(), "0-1-2-3-4");
}
