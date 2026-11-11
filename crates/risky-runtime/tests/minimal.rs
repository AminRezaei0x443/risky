//! Engine conformance without a Linux adapter, JIT, or external fixture files.
use risky_runtime::{
    CancelToken, Engine, Limits, Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig,
    SyscallContext, SyscallHandler, SyscallOutcome,
};
use std::time::Duration;

const EM_RISCV: u16 = 243;
const ET_EXEC: u16 = 2;
const PT_LOAD: u32 = 1;
const PF_R: u32 = 4;
const PF_X: u32 = 1;
const ENTRY: u64 = 0x10000;

/// Build a minimal static ELF64 RISC-V executable whose `.text` is the
/// given instructions, mapped at [`ENTRY`].
fn build_elf(prog: &[u32]) -> Vec<u8> {
    let text: Vec<u8> = prog.iter().flat_map(|w| w.to_le_bytes()).collect();
    let text_file_off: u64 = 0x1000; // page-aligned

    let mut out = vec![0u8; text_file_off as usize + text.len()];

    // ELF header
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2; // ELFCLASS64
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EI_VERSION
    // os/abi (7), abiversion (8), pad — leave zero
    write_u16(&mut out, 0x10, ET_EXEC);
    write_u16(&mut out, 0x12, EM_RISCV);
    write_u32(&mut out, 0x14, 1); // e_version
    write_u64(&mut out, 0x18, ENTRY); // e_entry
    write_u64(&mut out, 0x20, 0x40); // e_phoff
    write_u64(&mut out, 0x28, 0); // e_shoff
    write_u32(&mut out, 0x30, 0); // e_flags
    write_u16(&mut out, 0x34, 64); // e_ehsize
    write_u16(&mut out, 0x36, 56); // e_phentsize
    write_u16(&mut out, 0x38, 1); // e_phnum
    write_u16(&mut out, 0x3a, 0); // e_shentsize
    write_u16(&mut out, 0x3c, 0); // e_shnum
    write_u16(&mut out, 0x3e, 0); // e_shstrndx

    // Program header at 0x40
    let ph = 0x40;
    write_u32(&mut out, ph, PT_LOAD);
    write_u32(&mut out, ph + 4, PF_R | PF_X);
    write_u64(&mut out, ph + 8, text_file_off);
    write_u64(&mut out, ph + 0x10, ENTRY); // p_vaddr
    write_u64(&mut out, ph + 0x18, ENTRY); // p_paddr
    write_u64(&mut out, ph + 0x20, text.len() as u64); // p_filesz
    write_u64(&mut out, ph + 0x28, text.len() as u64); // p_memsz
    write_u64(&mut out, ph + 0x30, 0x1000); // p_align

    out[text_file_off as usize..].copy_from_slice(&text);
    out
}

fn write_u16(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}
fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}
fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[derive(Default)]
struct Host {
    calls: usize,
}
impl SyscallHandler for Host {
    fn dispatch(&mut self, ctx: SyscallContext<'_>) -> SyscallOutcome {
        self.calls += 1;
        assert_eq!(
            ctx.nr, 1024,
            "only the explicitly provided host operation exists"
        );
        SyscallOutcome::Exit(ctx.args[0] as i32)
    }
}

fn engines() -> Vec<Engine> {
    #[allow(unused_mut)]
    let mut result = vec![Engine::Reference, Engine::Fast];
    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    result.push(Engine::Jit);
    result
}

fn config(engine: Engine) -> RuntimeConfig {
    RuntimeConfig {
        mem_size: 128 * 1024,
        linux_stack: false,
        engine,
        limits: Limits {
            instruction_limit: 100,
            ..Limits::default()
        },
        ..RuntimeConfig::default()
    }
}

#[test]
fn custom_host_call_and_arithmetic_agree_across_engines() {
    // addi a0, zero, 40; addi a0, a0, 2; addi a7, zero, 1024; ecall
    let module = Module::from_elf(
        build_elf(&[0x02800513, 0x00250513, 0x40000893, 0x73]),
        &ModuleConfig::new(),
    )
    .unwrap();
    for engine in engines() {
        let mut rt = Runtime::instantiate_with(&module, config(engine), Host::default()).unwrap();
        assert!(
            matches!(rt.run_engine(), RunOutcome::Exited(42)),
            "{engine:?}"
        );
        assert_eq!(rt.syscalls.calls, 1);
    }
}

#[test]
fn loop_budget_is_cumulative_and_does_not_dispatch_host_calls() {
    let module = Module::from_elf(build_elf(&[0x0000006f]), &ModuleConfig::new()).unwrap(); // jal zero, 0
    for engine in engines() {
        let mut rt = Runtime::instantiate_with(&module, config(engine), Host::default()).unwrap();
        assert!(matches!(
            rt.run_engine(),
            RunOutcome::LimitReached("instruction_limit")
        ));
        let retired = rt.limit_state().retired;
        assert!(retired >= 100);
        assert!(matches!(
            rt.run_engine(),
            RunOutcome::LimitReached("instruction_limit")
        ));
        assert_eq!(rt.limit_state().retired, retired);
        assert_eq!(rt.syscalls.calls, 0);
    }
}

#[test]
fn cancellation_and_deadline_apply_before_guest_execution() {
    let module = Module::from_elf(build_elf(&[0x0000006f]), &ModuleConfig::new()).unwrap();
    for engine in engines() {
        let token = CancelToken::new();
        token.cancel();
        let mut cfg = config(engine);
        cfg.limits.cancel = Some(token);
        let mut rt = Runtime::instantiate_with(&module, cfg, Host::default()).unwrap();
        assert!(matches!(
            rt.run_engine(),
            RunOutcome::LimitReached("cancelled")
        ));
        assert_eq!(rt.limit_state().retired, 0);
        let mut cfg = config(engine);
        cfg.limits.wall_deadline = Some(Duration::ZERO);
        let mut rt = Runtime::instantiate_with(&module, cfg, Host::default()).unwrap();
        assert!(matches!(
            rt.run_engine(),
            RunOutcome::LimitReached("wall_deadline")
        ));
        assert_eq!(rt.syscalls.calls, 0);
    }
}

#[test]
fn readonly_code_and_out_of_bounds_access_remain_protected() {
    // sw zero, 0(zero): unmapped address zero.
    let module = Module::from_elf(build_elf(&[0x00002023]), &ModuleConfig::new()).unwrap();
    for engine in engines() {
        let mut rt = Runtime::instantiate_with(&module, config(engine), Host::default()).unwrap();
        assert!(rt.write_guest(ENTRY, &[0]).is_err());
        assert!(rt.read_guest(128 * 1024, 1).is_err());
        assert!(matches!(rt.run_engine(), RunOutcome::Trapped(_)));
        assert_eq!(rt.syscalls.calls, 0);
    }
}

#[test]
fn denied_operation_never_reaches_the_handler() {
    // Linux openat number is denied by empty capabilities, even for a custom handler.
    let module = Module::from_elf(build_elf(&[0x03800893, 0x73]), &ModuleConfig::new()).unwrap();
    for engine in engines() {
        let mut cfg = config(engine);
        cfg.halt_on_cap_deny = true;
        let mut rt = Runtime::instantiate_with(&module, cfg, Host::default()).unwrap();
        assert!(matches!(rt.run_engine(), RunOutcome::Halted(_)));
        assert_eq!(rt.syscalls.calls, 0);
    }
}

#[test]
fn fresh_instances_do_not_share_register_state() {
    let module = Module::from_elf(
        build_elf(&[0x00150513, 0x40000893, 0x73]),
        &ModuleConfig::new(),
    )
    .unwrap();
    for _ in 0..2 {
        let mut rt =
            Runtime::instantiate_with(&module, config(Engine::Fast), Host::default()).unwrap();
        assert!(matches!(rt.run_engine(), RunOutcome::Exited(1)));
    }
}

#[cfg(not(feature = "linux"))]
#[test]
fn linux_setup_is_rejected_when_the_adapter_is_not_built() {
    let module = Module::from_elf(build_elf(&[0x0000006f]), &ModuleConfig::new()).unwrap();
    let mut cfg = config(Engine::Fast);
    cfg.linux_stack = true;
    cfg.stack_top = cfg.mem_size as u64;
    assert!(Runtime::instantiate(&module, cfg).is_err());
    assert!(!RuntimeConfig::default().linux_stack);
}

#[cfg(not(feature = "jit"))]
#[test]
fn minimal_build_selects_an_interpreter() {
    assert_eq!(Engine::best(), Engine::Fast);
}

#[test]
fn arena_address_overflow_is_rejected_before_allocation() {
    let module = Module::from_elf(build_elf(&[0x0000006f]), &ModuleConfig::new()).unwrap();
    let mut cfg = config(Engine::Fast);
    cfg.mem_base = u64::MAX - 4095;
    assert!(matches!(
        Runtime::instantiate_with(&module, cfg, Host::default()),
        Err(risky_runtime::RuntimeError::InvalidLayout)
    ));
}

#[cfg(feature = "linux")]
#[test]
fn invalid_stack_geometry_is_rejected() {
    let module = Module::from_elf(build_elf(&[0x0000006f]), &ModuleConfig::new()).unwrap();
    for (top, size) in [(4096, 8192), (256 * 1024, 4096)] {
        let mut cfg = config(Engine::Fast);
        cfg.linux_stack = true;
        cfg.stack_top = top;
        cfg.stack_size = size;
        assert!(Runtime::instantiate_with(&module, cfg, Host::default()).is_err());
    }
}

#[cfg(all(feature = "linux", feature = "sparse"))]
#[test]
fn sparse_custom_handler_receives_the_same_heap_layout() {
    #[derive(Default)]
    struct LayoutHost(Option<(u64, u64, u64, u64)>);
    impl SyscallHandler for LayoutHost {
        fn dispatch(&mut self, _: SyscallContext<'_>) -> SyscallOutcome {
            SyscallOutcome::Exit(0)
        }
        fn configure_layout(&mut self, brk: u64, max: u64, floor: u64, top: u64) {
            assert!(self.0.is_none(), "configure the handler only once");
            self.0 = Some((brk, max, floor, top));
        }
    }
    let module = Module::from_elf(build_elf(&[0x0000006f]), &ModuleConfig::new()).unwrap();
    let mut cfg = config(Engine::Fast);
    cfg.mem_size = 1024 * 1024;
    cfg.linux_stack = true;
    cfg.stack_top = cfg.mem_size as u64;
    let contiguous =
        Runtime::instantiate_with(&module, cfg.clone(), LayoutHost::default()).unwrap();
    let sparse = Runtime::instantiate_sparse_with(&module, cfg, LayoutHost::default()).unwrap();
    let (brk, max, floor, top) = sparse
        .syscalls
        .0
        .expect("layout supplied to custom handler");
    assert!(brk < max && max == floor && floor < top);
    assert_eq!(sparse.syscalls.0, contiguous.syscalls.0);
}
