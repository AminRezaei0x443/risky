//! Copy-on-write isolation under the native JIT.
//!
//! Regression: `SparsePages::cow_clone` left the template's native page
//! cache granting `W` for a page that the clone now shares. On AArch64 the
//! inline store path trusted that cache, so a store by the template after a
//! spawn wrote straight into the shared page and the spawn saw it.

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

const ENTRY: u64 = 0x10000;
/// Inside the RW heap gap that sparse instantiation maps (see
/// `tests/cow_runtime.rs`).
const RW_ADDR: u64 = 0x20000;

/// `*(u64 *)RW_ADDR = a0; exit(0)`.
fn store_then_exit_elf() -> Vec<u8> {
    let prog: [u32; 5] = [
        0x0002_05b7, // lui  a1, 0x20        (a1 = RW_ADDR)
        0x00a5_b023, // sd   a0, 0(a1)
        0x0000_0513, // addi a0, x0, 0
        0x05d0_0893, // addi a7, x0, 93      (exit)
        0x0000_0073, // ecall
    ];
    let text: Vec<u8> = prog.iter().flat_map(|w| w.to_le_bytes()).collect();
    let text_off = 0x1000usize;
    let mut out = vec![0u8; text_off + text.len()];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 2;
    out[5] = 1;
    out[6] = 1;
    write_u16(&mut out, 0x10, 2);
    write_u16(&mut out, 0x12, 243);
    write_u32(&mut out, 0x14, 1);
    write_u64(&mut out, 0x18, ENTRY);
    write_u64(&mut out, 0x20, 0x40);
    write_u16(&mut out, 0x34, 64);
    write_u16(&mut out, 0x36, 56);
    write_u16(&mut out, 0x38, 1);
    let ph = 0x40;
    write_u32(&mut out, ph, 1); // PT_LOAD
    write_u32(&mut out, ph + 4, 0x5); // R|X
    write_u64(&mut out, ph + 8, text_off as u64);
    write_u64(&mut out, ph + 0x10, ENTRY);
    write_u64(&mut out, ph + 0x18, ENTRY);
    write_u64(&mut out, ph + 0x20, text.len() as u64);
    write_u64(&mut out, ph + 0x28, text.len() as u64);
    write_u64(&mut out, ph + 0x30, 0x1000);
    out[text_off..].copy_from_slice(&text);
    out
}
fn write_u16(b: &mut [u8], o: usize, v: u16) { b[o..o + 2].copy_from_slice(&v.to_le_bytes()); }
fn write_u32(b: &mut [u8], o: usize, v: u32) { b[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
fn write_u64(b: &mut [u8], o: usize, v: u64) { b[o..o + 8].copy_from_slice(&v.to_le_bytes()); }

fn run_store(rt: &mut Runtime<risky_syscall::LinuxLike, risky_memory::SparsePages>, value: u64) {
    let cpu = rt.cpu_mut();
    cpu.pc = ENTRY;
    cpu.xregs[10] = value;
    assert!(matches!(rt.run_jit(), RunOutcome::Exited(0)));
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
#[test]
fn template_store_after_spawn_does_not_reach_the_spawn() {
    let module = Module::from_elf(store_then_exit_elf(), &ModuleConfig::new()).unwrap();
    let mut template = Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();

    // First run: the store goes through the helper and fills the template's
    // native page cache for RW_ADDR's page with `W` permission.
    run_store(&mut template, 0x1111);
    assert_eq!(template.read_guest(RW_ADDR, 8).unwrap(), 0x1111u64.to_le_bytes());

    let mut spawn = Runtime::instantiate_sparse_from(&module, &template);
    assert_eq!(spawn.read_guest(RW_ADDR, 8).unwrap(), 0x1111u64.to_le_bytes());

    // Second template run: the same compiled block stores to the page that
    // is now shared with the spawn. The store must copy the page first.
    run_store(&mut template, 0x2222);
    assert_eq!(template.read_guest(RW_ADDR, 8).unwrap(), 0x2222u64.to_le_bytes());
    assert_eq!(
        spawn.read_guest(RW_ADDR, 8).unwrap(),
        0x1111u64.to_le_bytes(),
        "template store leaked into the copy-on-write spawn"
    );

    // And the reverse direction.
    run_store(&mut spawn, 0x3333);
    assert_eq!(spawn.read_guest(RW_ADDR, 8).unwrap(), 0x3333u64.to_le_bytes());
    assert_eq!(template.read_guest(RW_ADDR, 8).unwrap(), 0x2222u64.to_le_bytes());
}
