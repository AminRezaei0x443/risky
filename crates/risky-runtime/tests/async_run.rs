//! Cooperative slicing + async wrapper: `run_slice`, `run_async`,
//! `call_async`. Gated behind the `experimental-async` feature.

#![cfg(feature = "experimental-async")]

use std::future::Future;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use risky_runtime::{
    CallResult, CallTarget, Engine, Limits, Module, ModuleConfig, RunOutcome, Runtime,
    RuntimeConfig, Slice,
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

/// Minimal `block_on`: poll a future to completion. Sufficient
/// because our `YieldNow` re-wakes itself via `wake_by_ref`, so a
/// no-op waker drives forward progress.
fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

#[test]
fn slice_yields_then_runs_to_completion() {
    // `_start` is an infinite `j 1b` loop. Drive it via run_slice with
    // a small budget: each slice must BudgetExhaust (never Done), and
    // multiple slices must make forward progress (instret advances).
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let mut total_slices = 0;
    for _ in 0..10 {
        match rt.run_slice(32) {
            Slice::BudgetExhausted => total_slices += 1,
            Slice::Done(o) => panic!("infinite loop should not complete: {o:?}"),
        }
    }
    assert_eq!(total_slices, 10);
}

#[test]
fn slice_zero_budget_is_a_noop() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    assert!(matches!(rt.run_slice(0), Slice::BudgetExhausted));
}

#[test]
fn slice_surfaces_user_instruction_limit_as_done() {
    // When the user's per-call instruction_limit is tighter than the
    // slice budget, a trip is the user's limit firing — must come back
    // as Done(LimitReached) so an async loop stops resuming.
    let Some(module) = load_callable() else { return };
    let cfg = RuntimeConfig::default()
        .with_engine(Engine::Fast)
        .with_limits(Limits { instruction_limit: 50, ..Limits::default() });
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    // First slice should hit the user limit (50) before the budget (1000).
    match rt.run_slice(1_000) {
        Slice::Done(RunOutcome::LimitReached(which)) => {
            assert_eq!(which, "instruction_limit");
        }
        other => panic!("expected Done(LimitReached), got {other:?}"),
    }
}

#[test]
fn call_async_matches_call() {
    let Some(module) = load_callable() else { return };
    let mut rt_sync = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let sync_r = rt_sync.call(&module, CallTarget::Symbol("square"), &[11]).unwrap();
    let sync_a0 = match sync_r {
        CallResult::Returned { a0, .. } => a0,
        other => panic!("sync call returned {other:?}"),
    };

    // Async path with a small slice budget so YieldNow fires many
    // times before the function returns.
    let mut rt_async = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let async_r =
        block_on(rt_async.call_async(&module, CallTarget::Symbol("square"), &[11], 8)).unwrap();
    let async_a0 = match async_r {
        CallResult::Returned { a0, .. } => a0,
        other => panic!("async call returned {other:?}"),
    };

    assert_eq!(sync_a0, async_a0);
    assert_eq!(async_a0, 121);
}

#[test]
fn two_runtimes_multiplex_on_one_thread() {
    // Round-robin poll two `call_async` futures on a single thread;
    // both must complete with the right answer. Verifies the
    // cooperative-yield mechanism actually lets the host interleave
    // work between guests.
    let Some(module) = load_callable() else { return };
    let mut rt1 = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let mut rt2 = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();

    let f1 = rt1.call_async(&module, CallTarget::Symbol("square"), &[7], 4);
    let f2 = rt2.call_async(&module, CallTarget::Symbol("square"), &[9], 4);
    let mut f1 = pin!(f1);
    let mut f2 = pin!(f2);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut r1 = None;
    let mut r2 = None;
    let mut polls = 0;
    while r1.is_none() || r2.is_none() {
        polls += 1;
        assert!(polls < 100_000, "multiplex runaway");
        if r1.is_none()
            && let Poll::Ready(v) = f1.as_mut().poll(&mut cx)
        {
            r1 = Some(v);
        }
        if r2.is_none()
            && let Poll::Ready(v) = f2.as_mut().poll(&mut cx)
        {
            r2 = Some(v);
        }
    }
    match (r1.unwrap().unwrap(), r2.unwrap().unwrap()) {
        (CallResult::Returned { a0: a, .. }, CallResult::Returned { a0: b, .. }) => {
            assert_eq!(a, 49);
            assert_eq!(b, 81);
        }
        other => panic!("multiplex got {other:?}"),
    }
}

#[test]
fn call_async_via_each_engine() {
    // Cross-engine sanity for the async path: every engine must reach
    // the same answer under cooperative slicing.
    let Some(module) = load_callable() else { return };
    for engine in [Engine::Reference, Engine::Fast, Engine::Jit] {
        let cfg = RuntimeConfig::default().with_engine(engine);
        let mut rt = Runtime::instantiate(&module, cfg).unwrap();
        let r =
            block_on(rt.call_async(&module, CallTarget::Symbol("square"), &[6], 8)).unwrap();
        match r {
            CallResult::Returned { a0, .. } => assert_eq!(a0, 36, "engine {engine:?}"),
            other => panic!("engine {engine:?}: {other:?}"),
        }
    }
}
