//! M12.8 — `Runtime::builder()` fluent construction.

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{
    CallTarget, Engine, Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig,
};

fn load_callable() -> Option<Arc<Module>> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(Arc::new(
        Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap(),
    ))
}

#[test]
fn builder_equivalent_to_default_config() {
    // A no-setter builder must produce a Runtime that behaves
    // identically to `Runtime::instantiate(&module, default())`.
    let Some(module) = load_callable() else { return };
    let mut a = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let mut b = Runtime::builder().build(&module).unwrap();
    let ra = a.call(&module, CallTarget::Symbol("square"), &[7]).unwrap();
    let rb = b.call(&module, CallTarget::Symbol("square"), &[7]).unwrap();
    assert_eq!(format!("{ra:?}"), format!("{rb:?}"));
}

#[test]
fn builder_chains_engine_and_limits() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .engine(Engine::Fast)
        .limits(Limits { instruction_limit: 100, ..Limits::default() })
        .build(&module)
        .unwrap();
    // _start is an infinite loop — the tight limit should bind.
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::LimitReached("instruction_limit")));
}

#[test]
fn builder_argv_envp_flow_to_guest() {
    // echo_argc reports argc via exit code. Hand it 3 args through the
    // builder; expect exit code 3.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/echo_argc/target/riscv64imac-unknown-none-elf/release/echo_argc");
    if !path.exists() {
        eprintln!("skip: {path:?} not built");
        return;
    }
    let module = Module::from_elf(std::fs::read(&path).unwrap(), &ModuleConfig::new()).unwrap();
    let mut rt = Runtime::builder()
        .argv(vec![b"prog".to_vec(), b"alpha".to_vec(), b"beta".to_vec()])
        .build(&module)
        .unwrap();
    let outcome = rt.run();
    assert!(matches!(outcome, RunOutcome::Exited(3)), "got {outcome:?}");
}

#[test]
fn builder_mem_size_smaller_arena() {
    // Confirm mem_size flows through: shrink to 4 MiB and verify the
    // square call still works (it fits in 4 MiB).
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .mem_size(4 * 1024 * 1024)
        .build(&module)
        .unwrap();
    let r = rt.call(&module, CallTarget::Symbol("square"), &[5]).unwrap();
    use risky_runtime::CallResult;
    assert!(matches!(r, CallResult::Returned { a0: 25, .. }));
}

#[test]
fn builder_build_sparse() {
    // The sparse build endpoint produces a SparsePages-backed runtime.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .engine(Engine::Fast)
        .build_sparse(&module)
        .unwrap();
    let r = rt.call(&module, CallTarget::Symbol("add_one"), &[10]).unwrap();
    use risky_runtime::CallResult;
    assert!(matches!(r, CallResult::Returned { a0: 11, .. }));
}

#[test]
fn builder_build_with_custom_handler() {
    use risky_runtime::{SyscallContext, SyscallHandler, SyscallOutcome};

    struct CountingHandler {
        calls: usize,
    }
    impl SyscallHandler for CountingHandler {
        fn dispatch(&mut self, _ctx: SyscallContext<'_>) -> SyscallOutcome {
            self.calls += 1;
            SyscallOutcome::Exit(0)
        }
    }

    let Some(module) = load_callable() else { return };
    let rt = Runtime::builder()
        .build_with(&module, CountingHandler { calls: 0 })
        .unwrap();
    // The build endpoint returns the right typed Runtime — proves the
    // generic plumbing works. Just check the handler is reachable.
    assert_eq!(rt.syscalls.calls, 0);
}

#[test]
fn builder_current_config_inspection() {
    // current_config lets a caller inspect accumulated state without
    // consuming the builder — useful for tests / debug logs / merging.
    let b = Runtime::builder().engine(Engine::Reference).mem_size(8 * 1024 * 1024);
    assert_eq!(b.current_config().engine, Engine::Reference);
    assert_eq!(b.current_config().mem_size, 8 * 1024 * 1024);
}
