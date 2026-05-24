//! Tests for `Runtime::call`: invoke exported guest functions by symbol
//! or address, pass args via the RISC-V calling convention, recover the
//! return value when the guest returns to the sentinel.

use risky_runtime::{CallResult, CallTarget, Module, ModuleConfig, Runtime, RuntimeConfig};
use std::path::PathBuf;

fn load_callable() -> Option<Module> {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable");
    if !p.exists() {
        eprintln!("skip: {p:?} not built");
        return None;
    }
    let bytes = std::fs::read(&p).unwrap();
    Some(Module::from_elf(bytes, &ModuleConfig::new()).unwrap())
}

#[test]
fn call_add_one_by_symbol() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let r = rt.call(&module, CallTarget::Symbol("add_one"), &[41]).unwrap();
    match r {
        CallResult::Returned { a0, .. } => assert_eq!(a0, 42),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn call_square_by_symbol() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let r = rt.call(&module, CallTarget::Symbol("square"), &[7]).unwrap();
    match r {
        CallResult::Returned { a0, .. } => assert_eq!(a0, 49),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn call_by_address() {
    let Some(module) = load_callable() else { return };
    let addr = module.symbol("add_one").expect("symbol exists");
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let r = rt.call(&module, CallTarget::Addr(addr), &[100]).unwrap();
    match r {
        CallResult::Returned { a0, .. } => assert_eq!(a0, 101),
        other => panic!("got {other:?}"),
    }
}

#[test]
fn call_unknown_symbol_returns_error() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let err = rt.call(&module, CallTarget::Symbol("nope"), &[]);
    assert!(err.is_err());
}

#[test]
fn call_multiple_times_in_sequence() {
    // Reuse a single Runtime to invoke many calls — verifies that state
    // (sp, ra) is fresh enough on each call.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    for n in [1, 5, 10, 0] {
        let r = rt.call(&module, CallTarget::Symbol("square"), &[n]).unwrap();
        match r {
            CallResult::Returned { a0, .. } => assert_eq!(a0, n * n),
            other => panic!("n={n}, got {other:?}"),
        }
    }
}
