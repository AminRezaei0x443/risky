//! Multi-instance stress: many threads, one shared `Module`.
//!
//! Demonstrates the threading contract:
//!   * `Module` is shareable (`Arc<Module>` across threads).
//!   * Each thread instantiates its own `Runtime` from the shared
//!     module (a `Runtime` is `Send` but not `Sync`).
//!   * The JIT block cache lives on the `Module`, so once one thread
//!     compiles a block the others reuse it — observable via a
//!     `Tracer` counting fresh compiles.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use risky_runtime::{
    CallResult, CallTarget, Module, ModuleConfig, Runtime, RuntimeConfig, Tracer,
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

#[derive(Default)]
struct CompileCounter {
    compiles: AtomicU64,
}

impl Tracer for CompileCounter {
    fn on_block_compile(&self, _pc: u64, _ops: usize) {
        self.compiles.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn many_threads_share_one_module() {
    let Some(module) = load_callable() else { return };

    // Pre-warm: one call on the main thread compiles the `square`
    // blocks into the Module's shared JIT cache.
    {
        let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
        rt.call(&module, CallTarget::Symbol("square"), &[3]).unwrap();
    }

    const THREADS: usize = 8;
    const CALLS_PER_THREAD: u64 = 64;

    let handles: Vec<_> = (0..THREADS)
        .map(|tid| {
            let module = Arc::clone(&module);
            std::thread::spawn(move || {
                let counter = Arc::new(CompileCounter::default());
                let cfg = RuntimeConfig::default().with_tracer(counter.clone());
                let mut rt = Runtime::instantiate(&module, cfg).unwrap();

                for i in 0..CALLS_PER_THREAD {
                    // Mix inputs across threads so we exercise different
                    // a0 values without overlapping the pre-warm value.
                    let n = (tid as u64) * CALLS_PER_THREAD + i + 1;
                    let r = rt
                        .call(&module, CallTarget::Symbol("square"), &[n])
                        .unwrap();
                    match r {
                        CallResult::Returned { a0, .. } => {
                            assert_eq!(a0, n.wrapping_mul(n), "thread {tid} n={n}");
                        }
                        other => panic!("thread {tid} n={n}: {other:?}"),
                    }
                }

                counter.compiles.load(Ordering::Relaxed)
            })
        })
        .collect();

    let compiles_per_thread: Vec<u64> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();

    // The cache was pre-warmed on the main thread, so every worker
    // should hit the shared cache and pay zero cold-start compiles.
    // Any non-zero count means cross-thread cache reuse is broken.
    for (tid, n) in compiles_per_thread.iter().enumerate() {
        assert_eq!(*n, 0, "thread {tid} re-compiled {n} blocks despite warm cache");
    }
}

// Counts JIT compiles, so it needs a native JIT backend.
#[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[test]
fn module_clone_shares_jit_cache() {
    // `Module` is `Clone` (its inner Arcs are cheap to bump); a clone
    // must share the same JIT cache as the original, not start fresh.
    let Some(module) = load_callable() else { return };

    let counter = Arc::new(CompileCounter::default());
    let cfg = || RuntimeConfig::default().with_tracer(counter.clone());

    // Compile on the original.
    let mut rt = Runtime::instantiate(&module, cfg()).unwrap();
    rt.call(&module, CallTarget::Symbol("square"), &[4]).unwrap();
    let after_first = counter.compiles.load(Ordering::Relaxed);
    assert!(after_first > 0, "expected cold-start compiles on first call");

    // Drive the same workload through a *clone* of the module. If the
    // clone shared the JIT cache, no new compiles fire.
    let clone = (*module).clone();
    let mut rt2 = Runtime::instantiate(&clone, cfg()).unwrap();
    rt2.call(&clone, CallTarget::Symbol("square"), &[5]).unwrap();
    assert_eq!(
        counter.compiles.load(Ordering::Relaxed),
        after_first,
        "Module clone re-compiled blocks — JIT cache is not shared",
    );
}
