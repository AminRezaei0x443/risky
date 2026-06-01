//! M12.7 — cumulative `LimitState`. `instruction_limit` /
//! `syscall_limit` / `output_byte_limit` / `wall_deadline` apply
//! across the Runtime's lifetime instead of per-call.

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{
    Engine, Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig,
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
fn instret_persists_across_run_calls() {
    // Two calls into the same Runtime: cumulative instret should grow,
    // not reset on the second call.
    let Some(module) = load_callable() else { return };
    let cfg = RuntimeConfig::default()
        .with_engine(Engine::Fast)
        .with_limits(Limits { instruction_limit: 1_000, ..Limits::default() });
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();

    // First call: cap at 1000 — drives _start's infinite loop until limit hits.
    let r1 = rt.run();
    assert!(matches!(r1, RunOutcome::LimitReached("instruction_limit")));
    let after_first = rt.limit_state().retired;
    assert!(after_first >= 1_000, "first call should retire >= 1000, got {after_first}");

    // Second call with the same limit: should immediately hit the cap
    // because retired is already at the limit.
    let r2 = rt.run();
    assert!(matches!(r2, RunOutcome::LimitReached("instruction_limit")));
    let after_second = rt.limit_state().retired;
    assert_eq!(
        after_second, after_first,
        "second call should not retire any more — limit already binding"
    );
}

#[test]
fn reset_limits_lets_run_continue() {
    // After a hit limit, reset_limits() restarts the budget so the
    // guest can keep going.
    let Some(module) = load_callable() else { return };
    let cfg = RuntimeConfig::default()
        .with_engine(Engine::Fast)
        .with_limits(Limits { instruction_limit: 500, ..Limits::default() });
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();

    let r1 = rt.run();
    assert!(matches!(r1, RunOutcome::LimitReached("instruction_limit")));
    let first_retired = rt.limit_state().retired;
    assert!(first_retired >= 500);

    rt.reset_limits();
    assert_eq!(rt.limit_state().retired, 0, "reset_limits clears counters");

    // Second run with a fresh budget — should advance again.
    let r2 = rt.run();
    assert!(matches!(r2, RunOutcome::LimitReached("instruction_limit")));
    let second_retired = rt.limit_state().retired;
    assert!(
        second_retired >= 500,
        "second run after reset_limits should retire fresh batch, got {second_retired}"
    );
}

#[cfg(feature = "experimental-async")]
#[test]
fn instruction_limit_binds_cumulatively_across_slices() {
    use risky_runtime::Slice;
    // Slice loop drives `_start`'s infinite loop. With a 1000 cumulative
    // instruction cap and 32-insn slice budget, the loop should hit
    // Done(LimitReached) at ~31 slices, not run forever.
    let Some(module) = load_callable() else { return };
    let cfg = RuntimeConfig::default()
        .with_engine(Engine::Fast)
        .with_limits(Limits { instruction_limit: 1_000, ..Limits::default() });
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();

    let mut slices_taken = 0;
    let outcome = loop {
        slices_taken += 1;
        assert!(slices_taken < 1_000, "cumulative cap didn't bind");
        match rt.run_slice(32) {
            Slice::BudgetExhausted => continue,
            Slice::Done(o) => break o,
        }
    };
    assert!(matches!(outcome, RunOutcome::LimitReached("instruction_limit")));
    assert!(
        rt.limit_state().retired >= 1_000,
        "cumulative retired should hit cap, got {}",
        rt.limit_state().retired,
    );
    // Should be on the order of 1000/32 ≈ 31 slices, not infinity.
    assert!(slices_taken < 100, "expected ~31 slices, got {slices_taken}");
}
