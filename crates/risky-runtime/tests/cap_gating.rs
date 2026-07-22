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
fn default_is_deny_but_permissive_legacy_opts_back_in() {
    // M13.6: the default is now Caps::empty() (secure by default), so
    // host_alloc is DENIED unless a cap is granted...
    let Some(module) = load_callable() else { return };
    let mut deny_rt = Runtime::builder().build(&module).unwrap(); // default = empty
    assert!(
        matches!(deny_rt.host_alloc(64), Err(AllocError::Denied)),
        "default config must default-deny host_alloc"
    );

    // ...and pre-M13 callers opt back in with permissive_legacy().
    let mut allow_rt = Runtime::builder()
        .caps(Caps::permissive_legacy())
        .build(&module)
        .unwrap();
    let addr = allow_rt
        .host_alloc(64)
        .expect("permissive_legacy includes Cap::Mem");
    allow_rt.host_free(addr, 64);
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

/// M13.5: boundary-crossing syscalls are gated by capability kind. The
/// mediator denies them when the kind isn't granted (the guest sees -EPERM),
/// allows them when it is, and never gates non-boundary syscalls.
#[test]
fn syscall_gating_by_capability_kind() {
    use risky_runtime::{FileOps, PathPattern};

    let deny = CapMediator::new(Caps::empty());
    // openat (56) -> File
    assert!(matches!(
        deny.check(CapCheck::Syscall { nr: 56, args: [0; 6] }),
        CapDecision::Deny(DenyReason::NotGranted { cap_kind: "File" })
    ));
    // connect (203) -> Net
    assert!(matches!(
        deny.check(CapCheck::Syscall { nr: 203, args: [0; 6] }),
        CapDecision::Deny(DenyReason::NotGranted { cap_kind: "Net" })
    ));
    // getrandom (278) -> Rng
    assert!(matches!(
        deny.check(CapCheck::Syscall { nr: 278, args: [0; 6] }),
        CapDecision::Deny(DenyReason::NotGranted { cap_kind: "Rng" })
    ));
    // write (64) is not boundary-crossing — allowed even with no caps.
    assert!(matches!(
        deny.check(CapCheck::Syscall { nr: 64, args: [0; 6] }),
        CapDecision::Allow
    ));

    // Granting Cap::File lets openat through.
    let with_file = CapMediator::new(Caps::empty().grant(Cap::File {
        paths: vec![PathPattern::any()],
        ops: FileOps::ALL,
    }));
    assert!(matches!(
        with_file.check(CapCheck::Syscall { nr: 56, args: [0; 6] }),
        CapDecision::Allow
    ));

    // permissive_legacy (the default) grants every kind.
    let perm = CapMediator::new(Caps::permissive_legacy());
    assert!(matches!(
        perm.check(CapCheck::Syscall { nr: 56, args: [0; 6] }),
        CapDecision::Allow
    ));
    assert!(matches!(
        perm.check(CapCheck::Syscall { nr: 203, args: [0; 6] }),
        CapDecision::Allow
    ));
}
