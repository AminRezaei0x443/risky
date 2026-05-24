//! Drive the reference interpreter directly against SparsePages to prove
//! the backend is integration-ready. Runtime-level wiring (so the
//! upstream conformance corpus runs on SparsePages too) is M4 work, but
//! this test demonstrates GuestMemory parity at the interpreter
//! interface.

use risky_core::{Cpu64, StepOutcome, Trap, step};
use risky_memory::{Perm, SparsePages};

/// Compile a sequence of u32 instructions to bytes.
fn asm(prog: &[u32]) -> Vec<u8> {
    prog.iter().flat_map(|w: &u32| w.to_le_bytes()).collect()
}

#[test]
fn sparse_runs_addi_loop_and_ebreak() {
    // li t0, 5
    // li t1, 0
    // loop:
    //   addi t1, t1, 3
    //   addi t0, t0, -1
    //   bnez t0, loop
    // ebreak
    let prog = [
        0x00500293, // addi x5, x0, 5
        0x00000313, // addi x6, x0, 0
        0x00330313, // addi x6, x6, 3
        0xfff28293, // addi x5, x5, -1
        0xfe029ce3, // bne x5, x0, -8
        0x00100073, // ebreak
    ];
    let bytes = asm(&prog);
    let mut mem = SparsePages::new();
    let base = 0x1000;
    mem.map(base, 0x1000, Perm::RX).unwrap();
    mem.write_bytes_unchecked(base, &bytes).unwrap();

    let mut cpu = Cpu64::new();
    cpu.pc = base;
    for _ in 0..200 {
        match step(&mut cpu, &mut mem) {
            StepOutcome::Ok => continue,
            StepOutcome::Trapped(t) => {
                assert!(matches!(t, Trap::Breakpoint { .. }));
                break;
            }
        }
    }
    // t1 = 3 * 5 = 15
    assert_eq!(cpu.x(6), 15);
    assert_eq!(cpu.x(5), 0);
}

#[test]
fn sparse_supports_distant_pages_via_guest_memory_trait() {
    // SparsePages's defining capability: arbitrary high guest addresses
    // without an arena ceiling. ContigArena couldn't do this without
    // allocating ~1 TiB of host RAM up front.
    use risky_core::GuestMemory;
    let mut mem = SparsePages::new();
    mem.map(0x10_000, 0x1000, Perm::RW).unwrap();
    mem.map(0x20_000, 0x1000, Perm::RW).unwrap();
    mem.map(0x1_000_000_000, 0x1000, Perm::RW).unwrap(); // 64 GiB
    mem.write_u64(0x10_008, 0x1111_2222_3333_4444).unwrap();
    mem.write_u64(0x20_010, 0x5555_6666_7777_8888).unwrap();
    mem.write_u64(0x1_000_000_018, 0x9999_aaaa_bbbb_cccc).unwrap();
    assert_eq!(mem.read_u64(0x10_008).unwrap(), 0x1111_2222_3333_4444);
    assert_eq!(mem.read_u64(0x20_010).unwrap(), 0x5555_6666_7777_8888);
    assert_eq!(mem.read_u64(0x1_000_000_018).unwrap(), 0x9999_aaaa_bbbb_cccc);
    // Only 3 pages allocated — proves laziness.
    assert_eq!(mem.page_count(), 3);
}
