//! `mmap`, `munmap`, `mprotect`, and `madvise` against a real `ContigArena`:
//! permissions are applied and reused memory reads as zero.

use risky_core::{Cpu64, GuestMemory, MemFault, Perm};
use risky_memory::ContigArena;
use risky_syscall::{EINVAL, ENOMEM, LinuxLike, SyscallContext, SyscallHandler, nr};

const PAGE: u64 = 0x1000;
const FLOOR: u64 = 0x10_0000;
const TOP: u64 = 0x20_0000;
const ANON: u64 = 0x22; // MAP_PRIVATE | MAP_ANONYMOUS
const NO_FD: u64 = u64::MAX;
const R: u64 = 1;
const W: u64 = 2;
const X: u64 = 4;

/// A handler and an arena whose mmap region `[FLOOR, TOP)` is mapped
/// read-write, as the runtime maps it.
fn setup() -> (LinuxLike, ContigArena) {
    let mut mem = ContigArena::new(FLOOR, (TOP - FLOOR) as usize);
    mem.map(FLOOR, (TOP - FLOOR) as usize, Perm::RW).unwrap();
    let mut h = LinuxLike::new();
    h.passthrough_io = false;
    h.configure(FLOOR, FLOOR, FLOOR, TOP);
    (h, mem)
}

fn call(h: &mut LinuxLike, mem: &mut dyn GuestMemory, nr: u64, args: [u64; 6]) -> i64 {
    let mut cpu = Cpu64::new();
    h.dispatch(SyscallContext { cpu: &mut cpu, mem, nr, args });
    cpu.x(10) as i64
}

fn mmap(h: &mut LinuxLike, mem: &mut ContigArena, len: u64, prot: u64) -> i64 {
    call(h, mem, nr::MMAP, [0, len, prot, ANON, NO_FD, 0])
}

fn denied(r: Result<impl Sized, MemFault>) -> bool {
    matches!(r, Err(MemFault::PermissionDenied { .. }))
}

#[test]
fn reused_mmap_memory_reads_as_zero() {
    let (mut h, mut mem) = setup();
    let a = mmap(&mut h, &mut mem, 2 * PAGE, R | W) as u64;
    mem.write_u64(a, 0x1122_3344_5566_7788).unwrap();
    mem.write_u64(a + PAGE, 0x99).unwrap();
    assert_eq!(call(&mut h, &mut mem, nr::MUNMAP, [a, 2 * PAGE, 0, 0, 0, 0]), 0);
    // munmap revokes access.
    assert!(denied(mem.read_u64(a)));
    // LIFO reuse hands out the same pages, zeroed and accessible again; a
    // larger request also covers fresh pages below.
    let b = mmap(&mut h, &mut mem, 3 * PAGE, R | W) as u64;
    assert_eq!(b, a - PAGE);
    for off in (0..3 * PAGE).step_by(8) {
        assert_eq!(mem.read_u64(b + off), Ok(0), "offset {off:#x}");
    }
}

#[test]
fn host_alloc_and_free_follow_the_same_rules() {
    let (mut h, mut mem) = setup();
    let a = h.host_alloc(&mut mem, 64).unwrap();
    mem.write_u64(a, u64::MAX).unwrap();
    h.host_free(&mut mem, a, 64);
    assert!(denied(mem.read_u64(a)));
    let b = h.host_alloc(&mut mem, 64).unwrap();
    assert_eq!((b, mem.read_u64(b)), (a, Ok(0)));
}

#[test]
fn mmap_applies_prot() {
    let (mut h, mut mem) = setup();
    let none = mmap(&mut h, &mut mem, PAGE, 0) as u64;
    assert!(denied(mem.read_u8(none)));
    let ro = mmap(&mut h, &mut mem, PAGE, R) as u64;
    assert_eq!(mem.read_u8(ro), Ok(0));
    assert!(denied(mem.write_u8(ro, 1)));
    // RISC-V has no write-only pages: PROT_WRITE implies PROT_READ.
    let wo = mmap(&mut h, &mut mem, PAGE, W) as u64;
    mem.write_u8(wo, 5).unwrap();
    assert_eq!(mem.read_u8(wo), Ok(5));
    let x = mmap(&mut h, &mut mem, PAGE, R | X) as u64;
    assert_eq!(mem.fetch_u32(x), Ok(0));
    assert!(denied(mem.fetch_u32(wo)));
    // As on Linux, mmap ignores prot bits it does not know.
    let other = mmap(&mut h, &mut mem, PAGE, 0x10 | R) as u64;
    assert_eq!(mem.read_u8(other), Ok(0));
    assert!(denied(mem.write_u8(other, 1)));
}

#[test]
fn mprotect_changes_permissions_anywhere_mapped() {
    let (mut h, mut mem) = setup();
    let a = mmap(&mut h, &mut mem, 4 * PAGE, R | W) as u64;
    mem.write_u8(a + PAGE, 9).unwrap();
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [a + PAGE, PAGE, R, 0, 0, 0]), 0);
    assert!(denied(mem.write_u8(a + PAGE, 1)));
    assert_eq!(mem.read_u8(a + PAGE), Ok(9));
    mem.write_u8(a, 1).unwrap(); // neighbours keep their permissions
    mem.write_u8(a + 2 * PAGE, 1).unwrap();
    // A length that is not a page multiple covers the whole last page.
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [a, 1, 0, 0, 0, 0]), 0);
    assert!(denied(mem.read_u8(a + PAGE - 1)));
    // Unmapped memory, unaligned addresses, and unknown bits are errors.
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [TOP, PAGE, R, 0, 0, 0]), -ENOMEM);
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [a + 1, PAGE, R, 0, 0, 0]), -EINVAL);
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [a, PAGE, 0x10, 0, 0, 0]), -EINVAL);
    // PROT_SEM is accepted and has no effect.
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [a + 2 * PAGE, PAGE, 0x8 | R, 0, 0, 0]), 0);
    assert!(denied(mem.write_u8(a + 2 * PAGE, 1)));
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [a, u64::MAX, R, 0, 0, 0]), -ENOMEM);
    // Restoring the permissions makes the table one region again.
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [FLOOR, TOP - FLOOR, R | W, 0, 0, 0]), 0);
    assert_eq!((mem.jit_fast_base, mem.jit_fast_size), (FLOOR, TOP - FLOOR));
}

#[test]
fn munmap_needs_an_aligned_address_and_leaves_other_memory_alone() {
    let (mut h, mut mem) = setup();
    let a = mmap(&mut h, &mut mem, PAGE, R | W) as u64;
    assert_eq!(call(&mut h, &mut mem, nr::MUNMAP, [a + 8, PAGE, 0, 0, 0, 0]), -EINVAL);
    assert_eq!(call(&mut h, &mut mem, nr::MUNMAP, [a, 0, 0, 0, 0, 0]), -EINVAL);
    // Memory that mmap has not handed out stays as the embedder mapped it.
    assert_eq!(call(&mut h, &mut mem, nr::MUNMAP, [FLOOR, PAGE, 0, 0, 0, 0]), 0);
    mem.write_u8(FLOOR, 1).unwrap();
    mem.write_u8(a, 1).unwrap();
}

#[test]
fn madvise_dontneed_zeroes() {
    let (mut h, mut mem) = setup();
    let a = mmap(&mut h, &mut mem, 2 * PAGE, R | W) as u64;
    mem.write_u64(a, 7).unwrap();
    mem.write_u64(a + PAGE, 7).unwrap();
    assert_eq!(call(&mut h, &mut mem, nr::MADVISE, [a, 1, 0, 0, 0, 0]), 0); // MADV_NORMAL
    assert_eq!(call(&mut h, &mut mem, nr::MADVISE, [a, 1, 999, 0, 0, 0]), -EINVAL);
    assert_eq!(mem.read_u64(a), Ok(7));
    assert_eq!(call(&mut h, &mut mem, nr::MADVISE, [a, 1, 4, 0, 0, 0]), 0); // MADV_DONTNEED
    assert_eq!((mem.read_u64(a), mem.read_u64(a + PAGE)), (Ok(0), Ok(7)));
    assert_eq!(call(&mut h, &mut mem, nr::MADVISE, [a + 1, 1, 4, 0, 0, 0]), -EINVAL);
    assert_eq!(call(&mut h, &mut mem, nr::MADVISE, [TOP, 1, 4, 0, 0, 0]), -ENOMEM);
}

/// `ContigArena` whose permission changes fail, as the arena's do when a
/// split would exceed its region limit.
struct RejectsProtect<'a>(&'a mut ContigArena);

impl GuestMemory for RejectsProtect<'_> {
    fn read_u8(&self, a: u64) -> Result<u8, MemFault> { self.0.read_u8(a) }
    fn read_u16(&self, a: u64) -> Result<u16, MemFault> { self.0.read_u16(a) }
    fn read_u32(&self, a: u64) -> Result<u32, MemFault> { self.0.read_u32(a) }
    fn read_u64(&self, a: u64) -> Result<u64, MemFault> { self.0.read_u64(a) }
    fn write_u8(&mut self, a: u64, v: u8) -> Result<(), MemFault> { self.0.write_u8(a, v) }
    fn write_u16(&mut self, a: u64, v: u16) -> Result<(), MemFault> { self.0.write_u16(a, v) }
    fn write_u32(&mut self, a: u64, v: u32) -> Result<(), MemFault> { self.0.write_u32(a, v) }
    fn write_u64(&mut self, a: u64, v: u64) -> Result<(), MemFault> { self.0.write_u64(a, v) }
    fn fetch_u16(&self, a: u64) -> Result<u16, MemFault> { self.0.fetch_u16(a) }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemFault> { self.0.fetch_u32(a) }
    fn protect_range(&mut self, addr: u64, len: u64, _perm: Perm) -> Result<(), MemFault> {
        Err(MemFault::OutOfBounds { addr, len })
    }
}

/// A `munmap` whose permission change the memory rejects fails with ENOMEM
/// and changes nothing: the pages stay accessible and the allocator does
/// not reuse them.
#[test]
fn munmap_that_cannot_change_permissions_fails_and_changes_nothing() {
    let (mut h, mut mem) = setup();
    let a = mmap(&mut h, &mut mem, PAGE, R | W) as u64;
    mem.write_u64(a, 0x55).unwrap();
    let r = call(&mut h, &mut RejectsProtect(&mut mem), nr::MUNMAP, [a, PAGE, 0, 0, 0, 0]);
    assert_eq!(r, -ENOMEM);
    assert_eq!(mem.read_u64(a).unwrap(), 0x55, "the page is still mapped and unchanged");
    let b = mmap(&mut h, &mut mem, PAGE, R | W) as u64;
    assert_ne!(b, a, "the failed munmap did not return the page to the allocator");
}

/// Found by the `syscall_args` fuzz target: memory not yet handed out can
/// be `mprotect`ed (here to RWX), and `mmap` must still apply its own `prot`.
#[test]
fn mmap_applies_prot_to_memory_mprotected_before_it_was_handed_out() {
    let (mut h, mut mem) = setup();
    assert_eq!(call(&mut h, &mut mem, nr::MPROTECT, [TOP - PAGE, PAGE, R | W | X, 0, 0, 0]), 0);
    let a = mmap(&mut h, &mut mem, PAGE, R | W) as u64;
    assert_eq!(a, TOP - PAGE);
    assert!(denied(mem.fetch_u32(a)), "the page stayed executable");
}
