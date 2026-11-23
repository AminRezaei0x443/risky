//! Typed call API + `declare_calls!` macro.

use std::path::PathBuf;
use std::sync::Arc;

use risky_runtime::{
    Caps, HostInt, Limits, Module, ModuleConfig, Runtime, RuntimeConfig, TypedCallError,
    TypedCallResult, declare_calls,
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
    fn add_one(x: u64) -> u64;
    fn square(x: u64) -> u64;
}

// A second declaration of `square` with a `()` return — exercises
// the macro's default-return arm. Sub-module so the two wrappers
// don't collide.
mod ignore_return {
    risky_runtime::declare_calls! {
        pub fn square(x: u64);
    }
}

#[test]
fn declare_calls_basic_u64() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    match add_one(&mut rt, &module, 41).unwrap() {
        TypedCallResult::Returned(v) => assert_eq!(v, 42),
        other => panic!("{other:?}"),
    }
    match square(&mut rt, &module, 9).unwrap() {
        TypedCallResult::Returned(v) => assert_eq!(v, 81),
        other => panic!("{other:?}"),
    }
}

#[test]
fn declare_calls_void_return() {
    // `square_void` ignores the return value but still drives the
    // guest to completion.
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    match ignore_return::square(&mut rt, &module, 4).unwrap() {
        TypedCallResult::Returned(()) => {}
        other => panic!("{other:?}"),
    }
}

#[test]
fn typed_call_direct_with_various_ret_types() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();

    // square(7) = 49 — fits in any integer width.
    let r: TypedCallResult<u64> = rt.typed_call(&module, "square", (7u64,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(49)));

    let r: TypedCallResult<u32> = rt.typed_call(&module, "square", (7u64,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(49)));

    let r: TypedCallResult<i32> = rt.typed_call(&module, "square", (7u64,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(49)));

    // square(0) = 0 — exercise the bool-from-zero path.
    let r: TypedCallResult<bool> = rt.typed_call(&module, "square", (0u64,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(false)));
    let r: TypedCallResult<bool> = rt.typed_call(&module, "square", (3u64,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(true)));
}

#[test]
fn typed_call_unknown_symbol_errors() {
    let Some(module) = load_callable() else { return };
    let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
    let r: Result<TypedCallResult<u64>, _> = rt.typed_call(&module, "nope", (1u64,));
    assert!(matches!(r, Err(TypedCallError::UnknownSymbol(_))));
}

#[test]
fn typed_call_limit_reached_propagates() {
    // square(big) under a tiny budget hits the instruction limit and
    // surfaces as TypedCallResult::LimitReached (not an error).
    let Some(module) = load_callable() else { return };
    let cfg = RuntimeConfig::default()
        .with_limits(Limits { instruction_limit: 100, ..Limits::default() });
    let mut rt = Runtime::instantiate(&module, cfg).unwrap();
    let r: TypedCallResult<u64> = rt
        .typed_call(&module, "square", (1_000_000u64,))
        .unwrap();
    assert!(matches!(r, TypedCallResult::LimitReached("instruction_limit")));
}

#[test]
fn host_int_signed_sign_extends() {
    // i32 → u64 must sign-extend per RV64 ABI. We don't have a guest
    // helper that reads back a signed-int argument, so just exercise
    // the trait directly.
    assert_eq!((-1i32).into_arg(), u64::MAX);
    assert_eq!((1i32).into_arg(), 1u64);
    assert_eq!((-1i64).into_arg(), u64::MAX);

    // LP64 sign-extends 32-bit values, including unsigned ones; narrower
    // unsigned values are zero-extended.
    assert_eq!((u32::MAX).into_arg(), u64::MAX);
    assert_eq!((u8::MAX).into_arg(), 0xff);

    // bool round-trip.
    assert_eq!(true.into_arg(), 1);
    assert!(!<bool as HostInt>::from_ret(0));
    assert!(<bool as HostInt>::from_ret(7));

    // returns 0 and discards.
    assert_eq!(().into_arg(), 0);
    let _: () = <() as HostInt>::from_ret(123);
}

// Verifies the macro accepts visibility + attributes + 0..3 args +
// optional return. Just has to compile — no test body needed.
mod compile_only {
    use risky_runtime::declare_calls;
    declare_calls! {
        pub fn pub_fn(x: u32) -> i32;
        fn no_args() -> bool;
        fn three_args(a: u8, b: i16, c: u64) -> u64;
        #[doc = "An attribute-stamped wrapper."]
        fn with_doc(x: u64);
    }
}

// A minimal `SyscallHandler` that doesn't implement `host_alloc` —
// inherits the trait's default-returns-Unsupported behavior. Used to
// prove typed_call is now generic over the handler.
struct MinimalHandler;
impl risky_runtime::SyscallHandler for MinimalHandler {
    fn dispatch(
        &mut self,
        _ctx: risky_runtime::SyscallContext<'_>,
    ) -> risky_runtime::SyscallOutcome {
        risky_runtime::SyscallOutcome::Exit(0)
    }
}

#[test]
fn primitive_typed_call_works_with_custom_handler() {
    // Primitive-only typed_call never touches the allocator, so any
    // SyscallHandler (including one without host_alloc) works.
    let Some(module) = load_callable() else { return };
    let mut rt =
        Runtime::instantiate_with(&module, RuntimeConfig::default(), MinimalHandler).unwrap();
    let r: TypedCallResult<u64> = rt.typed_call(&module, "square", (6u64,)).unwrap();
    assert!(matches!(r, TypedCallResult::Returned(36)));
}

#[test]
fn buffer_typed_call_errors_with_handler_lacking_host_alloc() {
    use risky_runtime::AllocError;
    // Buffer args route through host_alloc — for a handler that uses
    // the default `Unsupported` impl, that surfaces cleanly as
    // TypedCallError::HostAlloc instead of a panic or silent error.
    let Some(module) = load_callable() else { return };
    // grant Cap::Mem so the *mediator* allows the alloc — we want to
    // exercise the handler's missing-host_alloc path (Unsupported), not the
    // capability default-deny (which is covered in cap_gating).
    let mut rt = Runtime::instantiate_with(
        &module,
        RuntimeConfig::default().with_caps(Caps::permissive_legacy()),
        MinimalHandler,
    )
    .unwrap();
    let r: Result<TypedCallResult<u64>, _> =
        rt.typed_call(&module, "sum_bytes", (b"hi" as &[u8],));
    assert!(matches!(
        r,
        Err(TypedCallError::HostAlloc(AllocError::Unsupported))
    ));
}
