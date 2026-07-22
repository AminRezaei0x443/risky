//! M12.6 — host-driven buffer ABI: `read_guest`/`write_guest`,
//! `host_alloc`/`host_free`, and `declare_calls!` with slice args.

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{
    Caps, Module, ModuleConfig, Runtime, RuntimeConfig, TypedCallResult, declare_calls,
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
fn read_write_guest_round_trips() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default().with_caps(Caps::permissive_legacy())).unwrap();
    let addr = rt.host_alloc(64).expect("host_alloc");
    let payload = b"hello, guest!";
    rt.write_guest(addr, payload).unwrap();
    let read_back = rt.read_guest(addr, payload.len()).unwrap();
    assert_eq!(read_back, payload);
    rt.host_free(addr, 64);
}

#[test]
fn host_alloc_lifo_reclaim_works() {
    // Allocate, free, allocate — second alloc reuses the first's slot
    // because the LIFO reclaim path bumps mmap_top back up.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default().with_caps(Caps::permissive_legacy())).unwrap();
    let a1 = rt.host_alloc(4096).unwrap();
    rt.host_free(a1, 4096);
    let a2 = rt.host_alloc(4096).unwrap();
    assert_eq!(a1, a2, "LIFO reclaim should return the same address");
    rt.host_free(a2, 4096);
}

#[test]
fn host_alloc_out_of_order_leaks_but_succeeds() {
    // a1, a2 allocated in order. Free a1 (older, not at mmap_top) —
    // that's NOT the top of the stack, so it leaks. Free a2 (newer) —
    // that IS the top and bumps mmap_top back up. Third alloc reuses
    // a2's slot but not a1's.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default().with_caps(Caps::permissive_legacy())).unwrap();
    let a1 = rt.host_alloc(4096).unwrap();
    let a2 = rt.host_alloc(4096).unwrap();
    assert!(a2 < a1, "mmap bumps down");
    rt.host_free(a1, 4096); // leaks (not LIFO)
    rt.host_free(a2, 4096); // reclaims
    let a3 = rt.host_alloc(4096).unwrap();
    assert_eq!(a3, a2, "after freeing the top, the next alloc reuses its slot");
}

declare_calls! {
    fn sum_bytes(input: &[u8]) -> u64;
}

#[test]
fn declare_calls_with_byte_slice() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default().with_caps(Caps::permissive_legacy())).unwrap();
    let payload = b"hello, guest!";
    let expected: u64 = payload.iter().map(|&b| u64::from(b)).sum();
    match sum_bytes(&mut rt, &module, payload).unwrap() {
        TypedCallResult::Returned(v) => assert_eq!(v, expected),
        other => panic!("{other:?}"),
    }
}

#[test]
fn declare_calls_repeated_buffer_calls_reclaim() {
    // Each call allocates+writes payload, then host_free releases it
    // (LIFO). Many sequential calls should NOT exhaust the mmap region.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default().with_caps(Caps::permissive_legacy())).unwrap();
    let payload = vec![1u8; 8192];
    let expected: u64 = payload.iter().map(|&b| u64::from(b)).sum();
    // Without LIFO reclaim, 10_000 × 8 KiB = 80 MiB would overflow the
    // ~48 MiB mmap region.
    for _ in 0..10_000 {
        match sum_bytes(&mut rt, &module, payload.as_slice()).unwrap() {
            TypedCallResult::Returned(v) => assert_eq!(v, expected),
            other => panic!("{other:?}"),
        }
    }
}

declare_calls! {
    fn sum_bytes_str(s: &str) -> u64;
}

#[test]
fn declare_calls_with_str() {
    // `&str` and `&[u8]` share the wire shape. We just have to look up
    // the same symbol — define another wrapper named `sum_bytes_str`
    // but the declared name has to match the guest symbol. So inline a
    // direct typed_call instead of the macro for this case.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default().with_caps(Caps::permissive_legacy())).unwrap();
    let s = "abc"; // bytes: 97, 98, 99 → sum 294
    let r: TypedCallResult<u64> = rt.typed_call(&module, "sum_bytes", (s,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(294)));
}
