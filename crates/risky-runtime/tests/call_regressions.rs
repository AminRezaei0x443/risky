//! Regression tests for typed-call argument staging, `call` in test-runner
//! mode, and zero-budget async slicing.

/// Build a static RV64 ELF from `(vaddr, flags, bytes)` segments; the entry is
/// the first segment's address.
fn elf(segments: &[(u64, u32, Vec<u8>)]) -> Vec<u8> {
    let phoff = 0x40usize;
    let mut data_off = 0x1000usize;
    let mut o = vec![0u8; phoff + 56 * segments.len()];
    o[0..4].copy_from_slice(b"\x7fELF");
    o[4] = 2;
    o[5] = 1;
    o[6] = 1;
    let w16 = |o: &mut Vec<u8>, p: usize, v: u16| o[p..p + 2].copy_from_slice(&v.to_le_bytes());
    let w32 = |o: &mut Vec<u8>, p: usize, v: u32| o[p..p + 4].copy_from_slice(&v.to_le_bytes());
    let w64 = |o: &mut Vec<u8>, p: usize, v: u64| o[p..p + 8].copy_from_slice(&v.to_le_bytes());
    w16(&mut o, 0x10, 2);
    w16(&mut o, 0x12, 243);
    w32(&mut o, 0x14, 1);
    w64(&mut o, 0x18, segments[0].0);
    w64(&mut o, 0x20, phoff as u64);
    w16(&mut o, 0x34, 64);
    w16(&mut o, 0x36, 56);
    w16(&mut o, 0x38, segments.len() as u16);
    for (i, (vaddr, flags, bytes)) in segments.iter().enumerate() {
        let ph = phoff + 56 * i;
        w32(&mut o, ph, 1);
        w32(&mut o, ph + 4, *flags);
        w64(&mut o, ph + 8, data_off as u64);
        w64(&mut o, ph + 16, *vaddr);
        w64(&mut o, ph + 24, *vaddr);
        w64(&mut o, ph + 32, bytes.len() as u64);
        w64(&mut o, ph + 40, bytes.len() as u64);
        w64(&mut o, ph + 48, 0x1000);
        o.resize(data_off, 0);
        o.extend_from_slice(bytes);
        data_off += 0x1000;
    }
    o
}

fn words(ws: &[u32]) -> Vec<u8> {
    ws.iter().flat_map(|w| w.to_le_bytes()).collect()
}

mod call_test_signal {
    use super::{elf, words};
    use risky_runtime::{CallResult, CallTarget, Engine, Module, ModuleConfig, RunMode, Runtime, RuntimeConfig};

    #[test]
    fn call_reports_a_test_signal_as_such() {
        // Code at 0x10000 stores 1 to `tohost` at 0x11000, then spins.
        let code = words(&[
            0x0001_12b7, // lui  t0, 0x11
            0x0010_0313, // addi t1, x0, 1
            0x0062_b023, // sd   t1, 0(t0)
            0x0000_006f, // j    .
        ]);
        let module = Module::from_elf(
            elf(&[(0x10000, 5, code), (0x11000, 6, vec![0; 8])]),
            &ModuleConfig::new(),
        )
        .unwrap();
        for engine in [Engine::Reference, Engine::Fast, Engine::Jit] {
            let cfg = RuntimeConfig {
                linux_stack: false,
                mem_size: 1 << 20,
                mode: RunMode::TestRunner { tohost_addr: 0x11000 },
                engine,
                ..RuntimeConfig::default()
            };
            let mut rt = Runtime::instantiate_with(&module, cfg, risky_runtime::DefaultHandler::default()).unwrap();
            let r = rt.call(&module, CallTarget::Addr(0x10000), &[]).unwrap();
            // Previously reported as Trapped(IllegalInstruction { raw: 1 }).
            assert!(matches!(r, CallResult::TestSignal { raw: 1 }), "{engine:?}: {r:?}");
        }
    }
}

#[cfg(all(feature = "linux", feature = "experimental-async"))]
mod async_zero_budget {
    use super::{elf, words};
    use risky_runtime::{CallResult, CallTarget, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    /// Poll `fut` to completion, failing instead of hanging.
    fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..10_000 {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
        }
        panic!("future did not complete");
    }

    fn exit_module(code: u32) -> Module {
        // li a0, code; li a7, 93; ecall
        let text = words(&[(code << 20) | (10 << 7) | 0x13, 0x05d0_0893, 0x0000_0073]);
        Module::from_elf(elf(&[(0x10000, 5, text)]), &ModuleConfig::new()).unwrap()
    }

    #[test]
    fn run_async_with_zero_budget_completes() {
        // Previously a zero budget never made progress.
        let module = exit_module(7);
        let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
        rt.syscalls.passthrough_io = false;
        assert!(matches!(block_on(rt.run_async(0)), RunOutcome::Exited(7)));
    }

    #[test]
    fn call_async_with_zero_budget_completes() {
        let module = exit_module(9);
        let mut rt = Runtime::instantiate(&module, RuntimeConfig::default()).unwrap();
        rt.syscalls.passthrough_io = false;
        let r = block_on(rt.call_async(&module, CallTarget::Addr(0x10000), &[], 0)).unwrap();
        assert!(matches!(r, CallResult::Exited(9)), "{r:?}");
    }
}

#[cfg(all(feature = "linux", feature = "typed"))]
mod typed_staging {
    use risky_runtime::{
        Cap, Caps, HostInt, Module, ModuleConfig, Runtime, RuntimeConfig, TypedCallError, TypedCallResult,
    };
    use std::path::PathBuf;
    use std::sync::Arc;

    fn load_callable() -> Option<Arc<Module>> {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../elfs/bench/target/riscv64imac-unknown-none-elf/release/callable");
        if !p.exists() {
            eprintln!("skip: {p:?} not built");
            return None;
        }
        Some(Arc::new(Module::from_elf(std::fs::read(&p).unwrap(), &ModuleConfig::new()).unwrap()))
    }

    fn runtime(module: &Module) -> Runtime {
        let caps = Caps::empty().grant(Cap::Mem { read: 0..u64::MAX, write: 0..u64::MAX });
        Runtime::instantiate(module, RuntimeConfig::default().with_caps(caps)).unwrap()
    }

    #[test]
    fn u32_arguments_are_sign_extended() {
        assert_eq!(0x8000_0000u32.into_arg(), 0xffff_ffff_8000_0000);
        assert_eq!(0x7fff_ffffu32.into_arg(), 0x7fff_ffff);
        assert_eq!(0xffffu16.into_arg(), 0xffff);
        let Some(module) = load_callable() else { return };
        let mut rt = runtime(&module);
        // add_one(-1 as a sign-extended 32-bit value) wraps to 0. Previously
        // the zero-extended argument gave 0x1_0000_0000.
        let r: TypedCallResult<u64> = rt.typed_call(&module, "add_one", (u32::MAX,)).unwrap();
        assert!(matches!(r, TypedCallResult::Returned(0)), "{r:?}");
    }

    #[test]
    fn empty_buffers_are_passed_with_a_valid_pointer() {
        let Some(module) = load_callable() else { return };
        let mut rt = runtime(&module);
        let before = rt.syscalls.mmap_top;
        // Previously an empty slice failed with HostAlloc(OutOfMemory).
        let r: TypedCallResult<u64> = rt.typed_call(&module, "sum_bytes", (&b""[..],)).unwrap();
        assert!(matches!(r, TypedCallResult::Returned(0)), "{r:?}");
        let r: TypedCallResult<u64> = rt.typed_call(&module, "sum_bytes", ("",)).unwrap();
        assert!(matches!(r, TypedCallResult::Returned(0)), "{r:?}");
        let r: TypedCallResult<u64> = rt.typed_call(&module, "sum_bytes", (&b"\x01\x02"[..],)).unwrap();
        assert!(matches!(r, TypedCallResult::Returned(3)), "{r:?}");
        assert_eq!(rt.syscalls.mmap_top, before, "every staged buffer was freed");
    }

    #[test]
    fn staging_errors_free_earlier_buffers() {
        let Some(module) = load_callable() else { return };
        let mut rt = runtime(&module);
        let before = rt.syscalls.mmap_top;
        let b: &[u8] = b"x";
        // Four buffers fill a0..a7; the fifth argument fails after they were
        // allocated. Previously those four allocations leaked.
        let r: Result<TypedCallResult<u64>, _> = rt.typed_call(&module, "sum_bytes", (b, b, b, b, 1u8));
        assert!(matches!(r, Err(TypedCallError::TooManyArgs { requested: 9 })), "{r:?}");
        assert_eq!(rt.syscalls.mmap_top, before);
        // A buffer that does not fit is refused before anything is allocated.
        let r: Result<TypedCallResult<u64>, _> =
            rt.typed_call(&module, "sum_bytes", (1u64, 2u64, 3u64, 4u64, 5u64, 6u64, 7u64, b));
        assert!(matches!(r, Err(TypedCallError::TooManyArgs { requested: 9 })), "{r:?}");
        assert_eq!(rt.syscalls.mmap_top, before);
        // The allocator is still usable.
        let r: TypedCallResult<u64> = rt.typed_call(&module, "sum_bytes", (b,)).unwrap();
        assert!(matches!(r, TypedCallResult::Returned(120)), "{r:?}");
    }
}
