#![no_main]
//! Fuzz `LinuxLike::dispatch` with guest-chosen syscall numbers and
//! arguments.
//!
//! Each input is initial guest data (paths, iovecs, buffers) and a sequence
//! of calls. Arguments are drawn from small integers, addresses in the data
//! page, the read-only page, the brk/mmap region, the last mapping, and raw
//! 64-bit values. Guest stores can be interleaved with the calls.
//! After every call the target checks:
//!
//! - the result is a value or a Linux errno (`-4095..=-1`);
//! - the program break and `mmap_top` stay inside their configured ranges;
//! - a successful `mmap` returns a page-aligned range inside the mmap region
//!   that reads as zero and has the permissions `prot` asked for;
//! - after a successful `mprotect` every page of the range has the
//!   requested permissions;
//! - after `munmap`, the handed-out part of the range is inaccessible.
use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use risky_core::Cpu64;
use risky_memory::{ContigArena, GuestMemory, Perm};
use risky_syscall::entropy::Seeded;
use risky_syscall::vfs::InMemory;
use risky_syscall::{LinuxLike, SyscallContext, SyscallHandler, SyscallOutcome, nr};

const BASE: u64 = 0x1_0000;
const DATA: u64 = BASE; // 64 KiB read-write, filled from the input
const RO: u64 = 0x2_0000; // 4 KiB read-only
const HEAP: u64 = 0x2_1000; // brk then mmap, read-write
const BRK_MAX: u64 = 0x4_0000;
const TOP: u64 = 0x11_0000;
const PAGE: u64 = 0x1000;

const NRS: &[u64] = &[
    nr::GETCWD, nr::FCNTL, nr::IOCTL, nr::UNLINKAT, nr::GETDENTS64, nr::READLINKAT,
    nr::NEWFSTATAT, nr::FSTAT, nr::OPENAT, nr::CLOSE, nr::LSEEK, nr::READ, nr::WRITE,
    nr::READV, nr::WRITEV, nr::CLOCK_GETTIME, nr::GETTIMEOFDAY, nr::UNAME, nr::BRK,
    nr::MUNMAP, nr::MMAP, nr::MPROTECT, nr::MADVISE, nr::PRLIMIT64, nr::GETRANDOM,
    nr::GETPID, nr::SET_TID_ADDRESS, nr::FUTEX, nr::RSEQ,
];

#[derive(Arbitrary, Debug)]
enum Arg {
    Small(i8),
    Data(u16),
    ReadOnly(u16),
    Heap(u32),
    Page(u8),
    /// An offset from the address the last successful `mmap` returned.
    LastMap(u16),
    Raw(u64),
}

impl Arg {
    fn value(&self, last_map: u64) -> u64 {
        match *self {
            Arg::LastMap(off) => last_map + u64::from(off),
            Arg::Small(v) => v as i64 as u64,
            Arg::Data(off) => DATA + u64::from(off),
            Arg::ReadOnly(off) => RO + u64::from(off % PAGE as u16),
            Arg::Heap(off) => HEAP + u64::from(off) % (TOP - HEAP),
            // Page-aligned addresses and lengths, for the memory calls.
            Arg::Page(n) => HEAP + (u64::from(n) * PAGE) % (TOP - HEAP),
            Arg::Raw(v) => v,
        }
    }
}

#[derive(Arbitrary, Debug)]
enum Call {
    Syscall {
        nr: u8,
        raw_nr: Option<u16>,
        args: [Arg; 6],
    },
    /// A guest store, as code between syscalls would do.
    Store { addr: Arg, value: u64 },
    /// Well-formed memory calls, so sequences such as map, store, unmap,
    /// and map again are easy to reach. `pages` is the length in pages.
    Mmap { pages: u8, prot: u8 },
    Munmap { addr: Arg, pages: u8 },
    Mprotect { addr: Arg, pages: u8, prot: u8 },
}

#[derive(Arbitrary, Debug)]
struct Input {
    data: Vec<u8>,
    calls: Vec<Call>,
}

fn readable(mem: &ContigArena, a: u64) -> bool {
    mem.read_u8(a).is_ok()
}

fn writable(mem: &mut ContigArena, a: u64) -> bool {
    let Ok(v) = mem.read_u8(a).or_else(|_| mem.read_bytes_unchecked(a, 1).map(|b| b[0])) else {
        return false;
    };
    mem.write_u8(a, v).is_ok()
}

fn executable(mem: &ContigArena, a: u64) -> bool {
    mem.fetch_u16(a).is_ok()
}

/// Every page of `[addr, addr + len)` has exactly the access `prot` asks
/// for (`PROT_WRITE` implies `PROT_READ`).
fn check_prot(mem: &mut ContigArena, addr: u64, len: u64, prot: u64, what: &str) {
    let (r, w, x) = (prot & 3 != 0, prot & 2 != 0, prot & 4 != 0);
    let mut a = addr;
    while a < addr + len {
        assert_eq!(readable(mem, a), r, "{what}: read at {a:#x}, prot {prot}");
        assert_eq!(writable(mem, a), w, "{what}: write at {a:#x}, prot {prot}");
        assert_eq!(executable(mem, a), x, "{what}: fetch at {a:#x}, prot {prot}");
        a += PAGE;
    }
}

fuzz_target!(|input: Input| {
    let mut mem = ContigArena::new(BASE, (TOP - BASE) as usize);
    mem.map(DATA, 0x1_0000, Perm::RW).unwrap();
    mem.map(RO, PAGE as usize, Perm::R).unwrap();
    mem.map(HEAP, (TOP - HEAP) as usize, Perm::RW).unwrap();
    let n = input.data.len().min(0x1_0000);
    mem.write_bytes_unchecked(DATA, &input.data[..n]).unwrap();
    mem.write_bytes_unchecked(RO, b"/etc/hello\0").unwrap();

    let mut fs = InMemory::new();
    fs.insert("/etc/hello", b"hello world\n".to_vec());
    fs.insert("/a", vec![7; 5000]);
    let mut h = LinuxLike::new().with_vfs(fs).with_entropy(Seeded::new(1));
    h.passthrough_io = false;
    h.configure(HEAP, BRK_MAX, BRK_MAX, TOP);

    let mut last_map = TOP;
    for call in input.calls.iter().take(64) {
        let (number, args) = match call {
            Call::Store { addr, value } => {
                let _ = mem.write_u64(addr.value(last_map) & !7, *value);
                continue;
            }
            Call::Syscall { nr, raw_nr, args } => (
                raw_nr.map_or(NRS[usize::from(*nr) % NRS.len()], u64::from),
                args.each_ref().map(|a| a.value(last_map)),
            ),
            Call::Mmap { pages, prot } => {
                (nr::MMAP, [0, (u64::from(*pages) + 1) * PAGE, u64::from(prot & 7), 0x22, u64::MAX, 0])
            }
            Call::Munmap { addr, pages } => {
                (nr::MUNMAP, [addr.value(last_map) & !(PAGE - 1), u64::from(*pages) * PAGE, 0, 0, 0, 0])
            }
            Call::Mprotect { addr, pages, prot } => (
                nr::MPROTECT,
                [addr.value(last_map) & !(PAGE - 1), u64::from(*pages) * PAGE, u64::from(prot & 7), 0, 0, 0],
            ),
        };
        let top_before = h.mmap_top;
        let mut cpu = Cpu64::new();
        let out = h.dispatch(SyscallContext { cpu: &mut cpu, mem: &mut mem, nr: number, args });
        if matches!(out, SyscallOutcome::Exit(_)) {
            return;
        }
        let ret = cpu.x(10) as i64;
        assert!(ret >= -4095, "nr {number}: result {ret} is not an errno");
        assert!(HEAP <= h.brk_current && h.brk_current <= BRK_MAX, "break {:#x}", h.brk_current);
        assert!(BRK_MAX <= h.mmap_top && h.mmap_top <= TOP, "mmap_top {:#x}", h.mmap_top);
        if ret < 0 {
            continue;
        }
        let (addr, len, prot) = (args[0], args[1], args[2]);
        match number {
            nr::MMAP => {
                let a = ret as u64;
                last_map = a;
                let len = len.next_multiple_of(PAGE);
                assert_eq!(a, h.mmap_top);
                assert_eq!(a % PAGE, 0);
                assert!(a >= BRK_MAX && a + len == top_before, "mmap {a:#x}+{len:#x}");
                let bytes = mem.read_bytes_unchecked(a, len as usize).unwrap();
                assert!(bytes.iter().all(|&b| b == 0), "mmap at {a:#x} is not zeroed");
                check_prot(&mut mem, a, len, prot, "mmap");
            }
            nr::MPROTECT => {
                check_prot(&mut mem, addr, len.next_multiple_of(PAGE), prot, "mprotect");
            }
            nr::MUNMAP => {
                let lo = addr.max(top_before);
                let hi = addr.saturating_add(len.next_multiple_of(PAGE)).min(TOP);
                let mut a = lo;
                while a < hi {
                    assert!(!readable(&mem, a) && !writable(&mut mem, a), "munmap left {a:#x} accessible");
                    a += PAGE;
                }
            }
            _ => {}
        }
    }
});
