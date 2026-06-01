//! M13.2 — Mediator trait + first capability gate (`host_alloc`
//! checked against `Cap::Mem`).

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{
    AllocError, Cap, CapCheck, CapDecision, CapMediator, Caps, DenyReason, Mediator, Module,
    ModuleConfig, Runtime, TypedCallError, TypedCallResult, declare_calls,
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

declare_calls! {
    fn sum_bytes(input: &[u8]) -> u64;
}

#[test]
fn host_alloc_denied_without_cap_mem() {
    // Caps::empty() — no Cap::Mem granted. host_alloc must surface
    // AllocError::Denied instead of carving a region.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .caps(Caps::empty())
        .build(&module)
        .unwrap();
    let r = rt.host_alloc(64);
    assert!(matches!(r, Err(AllocError::Denied)), "got {r:?}");
}

#[test]
fn host_alloc_allowed_with_cap_mem() {
    // Grant Cap::Mem explicitly → host_alloc works.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .caps(Caps::empty().grant(Cap::Mem {
            read: 0..u64::MAX,
            write: 0..u64::MAX,
        }))
        .build(&module)
        .unwrap();
    let addr = rt.host_alloc(64).expect("Cap::Mem should permit host_alloc");
    // Sanity: can write + read back through the granted alloc.
    rt.write_guest(addr, b"hello").unwrap();
    let r = rt.read_guest(addr, 5).unwrap();
    assert_eq!(r, b"hello");
    rt.host_free(addr, 64);
}

#[test]
fn typed_call_with_buffer_denied_without_cap_mem() {
    // The buffer-arg path in declare_calls! routes through
    // host_alloc. Without Cap::Mem, the typed call should surface
    // TypedCallError::HostAlloc(AllocError::Denied).
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .caps(Caps::empty())
        .build(&module)
        .unwrap();
    let r = sum_bytes(&mut rt, &module, b"hi");
    assert!(
        matches!(r, Err(TypedCallError::HostAlloc(AllocError::Denied))),
        "got {r:?}"
    );
}

#[test]
fn typed_call_with_buffer_allowed_with_cap_mem() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder()
        .caps(
            Caps::empty()
                .grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX }),
        )
        .build(&module)
        .unwrap();
    let r = sum_bytes(&mut rt, &module, b"abc").unwrap();
    assert!(matches!(r, TypedCallResult::Returned(294))); // 97+98+99
}

#[test]
fn permissive_legacy_default_keeps_host_alloc_working() {
    // RuntimeConfig::default() = permissive_legacy → host_alloc must
    // work without explicitly granting Cap::Mem. This is the
    // backwards-compat path for pre-M13 callers.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::builder().build(&module).unwrap(); // default caps
    let addr = rt.host_alloc(64).expect("permissive_legacy includes Cap::Mem");
    rt.host_free(addr, 64);
}

#[test]
fn cap_mediator_decides_directly() {
    // Direct unit test of CapMediator without instantiating a runtime.
    let deny = CapMediator::new(Caps::empty());
    match deny.check(CapCheck::MemAlloc { len: 32 }) {
        CapDecision::Deny(DenyReason::NotGranted { cap_kind }) => {
            assert_eq!(cap_kind, "Mem");
        }
        other => panic!("expected Deny(NotGranted), got {other:?}"),
    }
    let allow = CapMediator::new(
        Caps::empty().grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX }),
    );
    assert!(matches!(allow.check(CapCheck::MemAlloc { len: 32 }), CapDecision::Allow));
}
