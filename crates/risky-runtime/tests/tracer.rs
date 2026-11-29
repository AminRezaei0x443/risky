//! Observability hooks: a `Tracer` attached via `with_tracer` receives
//! JIT block-compile / dispatch events, syscall dispatch, and
//! limit-trip notifications.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::path::PathBuf;

use risky_runtime::{
    CallTarget, Limits, Module, ModuleConfig, Runtime, RuntimeConfig, Tracer,
};

/// Records every hook invocation for later assertions.
#[derive(Default)]
struct RecordingTracer {
    compiles: AtomicU64,
    dispatches: AtomicU64,
    syscalls: AtomicU64,
    limits: Mutex<Vec<String>>,
}

impl Tracer for RecordingTracer {
    fn on_block_compile(&self, _pc: u64, _ops: usize) {
        self.compiles.fetch_add(1, Ordering::Relaxed);
    }
    fn on_jit_dispatch(&self, _pc: u64, _hit: bool) {
        self.dispatches.fetch_add(1, Ordering::Relaxed);
    }
    fn on_syscall(&self, _nr: u64, _args: &[u64; 6]) {
        self.syscalls.fetch_add(1, Ordering::Relaxed);
    }
    fn on_limit(&self, which: &str) {
        self.limits.lock().unwrap().push(which.to_string());
    }
}

fn load_callable() -> Option<Module> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    Some(Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap())
}

#[cfg(all(feature = "jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
#[test]
fn tracer_observes_jit_compile_and_dispatch() {
    let Some(module) = load_callable() else { return };
    let tracer = Arc::new(RecordingTracer::default());
    let cfg = RuntimeConfig::default()
        .with_engine(risky_runtime::Engine::Jit)
        .with_tracer(tracer.clone());
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    rt.call(&module, CallTarget::Symbol("square"), &[5]).unwrap();

    assert!(
        tracer.compiles.load(Ordering::Relaxed) >= 1,
        "expected at least one block compile"
    );
    assert!(
        tracer.dispatches.load(Ordering::Relaxed) >= 1,
        "expected at least one jit dispatch"
    );
}

#[test]
fn tracer_observes_limit_trip() {
    let Some(module) = load_callable() else { return };
    let tracer = Arc::new(RecordingTracer::default());
    // square loops `n` times; a tiny budget against a big input trips
    // the instruction limit before it can return.
    let cfg = RuntimeConfig::default()
        .with_limits(Limits { instruction_limit: 1_000, ..Limits::default() })
        .with_tracer(tracer.clone());
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    rt.call(&module, CallTarget::Symbol("square"), &[1_000_000]).unwrap();

    let limits = tracer.limits.lock().unwrap();
    assert_eq!(limits.as_slice(), ["instruction_limit"], "got {limits:?}");
}

#[test]
fn tracer_observes_syscalls() {
    // `hello` issues a write then exits — both go through ECALL.
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/hello/target/riscv64imac-unknown-none-elf/release/hello");
    if !path.exists() {
        eprintln!("skip: {path:?} not built");
        return;
    }
    let module = Module::from_elf(std::fs::read(&path).unwrap(), &ModuleConfig::new()).unwrap();
    let tracer = Arc::new(RecordingTracer::default());
    let cfg = RuntimeConfig::default().with_tracer(tracer.clone());
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    rt.run();

    assert!(
        tracer.syscalls.load(Ordering::Relaxed) >= 1,
        "expected at least one syscall dispatch"
    );
}

#[test]
fn no_tracer_by_default() {
    // Sanity: default config has no tracer, and runs fine without one.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let r = rt.call(&module, CallTarget::Symbol("add_one"), &[7]).unwrap();
    matches!(r, risky_runtime::CallResult::Returned { a0: 8, .. })
        .then_some(())
        .expect("add_one(7) should return 8");
}

/// the syscall hook now receives the argument registers, not just the
/// number — so the capability layer can gate by argument. The `hello` fixture
/// does `write(fd=1, buf, len=17)`; assert the tracer observes those args.
#[test]
fn on_syscall_receives_args() {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/hello/target/riscv64imac-unknown-none-elf/release/hello");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return;
    }
    let module = Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap();

    #[derive(Default)]
    struct ArgCapture(Mutex<Vec<(u64, [u64; 6])>>);
    impl Tracer for ArgCapture {
        fn on_syscall(&self, nr: u64, args: &[u64; 6]) {
            self.0.lock().unwrap().push((nr, *args));
        }
    }

    let cap = Arc::new(ArgCapture::default());
    let mut rt =
        Runtime::instantiate(&module, RuntimeConfig::default().with_tracer(cap.clone())).unwrap();
    rt.syscalls.passthrough_io = false;
    let _ = rt.run();

    let calls = cap.0.lock().unwrap();
    // RV64 Linux `write` is syscall 64; a0 = fd (stdout = 1), a2 = len.
    let write = calls
        .iter()
        .find(|(nr, _)| *nr == 64)
        .expect("write syscall observed via tracer");
    assert_eq!(write.1[0], 1, "write fd arg (a0) should be stdout");
    assert_eq!(write.1[2], 17, "write len arg (a2) should be 17");
}
