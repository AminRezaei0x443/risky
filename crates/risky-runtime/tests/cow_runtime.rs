//! M17.3 — runtime-level copy-on-write instantiation.
//! `Runtime::instantiate_sparse_from` spawns instances that share a
//! template's memory image; pages copy only on first write.

use risky_runtime::{Module, ModuleConfig, RunOutcome, Runtime, RuntimeConfig};

// Hand-built ELF: exit(0). Same construction pattern as tests/limits.rs.
fn exit0_elf() -> Vec<u8> {
    const ENTRY: u64 = 0x10000;
    let prog: [u32; 3] = [
        0x00000513, // addi a0, x0, 0
        0x05d00893, // addi a7, x0, 93 (exit)
        0x00000073, // ecall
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

// An address inside the RW heap gap the sparse instantiate maps between
// the program break and the stack base (text ends at ~0x11000).
const RW_ADDR: u64 = 0x20000;

#[test]
fn cow_spawn_shares_pages_and_isolates_writes() {
    let module = Module::from_elf(exit0_elf(), &ModuleConfig::new()).unwrap();
    let mut template =
        Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    let resident = template.mem().resident_pages();
    assert!(resident > 0);

    let mut a = Runtime::instantiate_sparse_from(&module, &template);
    let mut b = Runtime::instantiate_sparse_from(&module, &template);

    // Every resident page is shared right after the spawn — no bytes copied.
    assert_eq!(a.mem().resident_pages(), resident);
    assert_eq!(a.mem().shared_pages(), resident);
    assert_eq!(b.mem().shared_pages(), resident);

    // Write in A: only A's touched page unshares; B and the template
    // still see the original bytes.
    a.write_guest(RW_ADDR, b"AAAA").unwrap();
    assert_eq!(a.read_guest(RW_ADDR, 4).unwrap(), b"AAAA");
    assert_eq!(b.read_guest(RW_ADDR, 4).unwrap(), &[0, 0, 0, 0]);
    assert_eq!(template.read_guest(RW_ADDR, 4).unwrap(), &[0, 0, 0, 0]);
    assert_eq!(a.mem().shared_pages(), resident - 1, "one page should have unshared");
    assert_eq!(b.mem().shared_pages(), resident, "B untouched");

    // And the reverse: B's writes don't leak into A.
    b.write_guest(RW_ADDR, b"BBBB").unwrap();
    assert_eq!(a.read_guest(RW_ADDR, 4).unwrap(), b"AAAA");
    assert_eq!(b.read_guest(RW_ADDR, 4).unwrap(), b"BBBB");
}

#[test]
fn hundred_spawns_share_one_image() {
    let module = Module::from_elf(exit0_elf(), &ModuleConfig::new()).unwrap();
    let mut template =
        Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();
    let resident = template.mem().resident_pages();

    let mut spawns: Vec<_> = (0..100)
        .map(|_| Runtime::instantiate_sparse_from(&module, &template))
        .collect();
    for s in &mut spawns {
        assert_eq!(s.mem().resident_pages(), resident);
        assert_eq!(s.mem().shared_pages(), resident);
    }
    // The template's pages are shared with all 100 spawns.
    assert_eq!(template.mem().shared_pages(), resident);
}

#[test]
fn spawned_runtimes_run_to_completion() {
    let module = Module::from_elf(exit0_elf(), &ModuleConfig::new()).unwrap();
    let template =
        Runtime::instantiate_sparse(&module, RuntimeConfig::default()).unwrap();

    // Reference, fast, and (on native hosts) JIT all run a spawn fine.
    let mut a = Runtime::instantiate_sparse_from(&module, &template);
    assert!(matches!(a.run(), RunOutcome::Exited(0)));

    let mut b = Runtime::instantiate_sparse_from(&module, &template);
    assert!(matches!(b.run_fast(), RunOutcome::Exited(0)));

    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    {
        let mut c = Runtime::instantiate_sparse_from(&module, &template);
        assert!(matches!(c.run_jit(), RunOutcome::Exited(0)));
    }
}
