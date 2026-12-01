//! Regression tests for guest-controlled lengths, addresses, and directory
//! listings handled by `LinuxLike::dispatch`. Each test drives the real
//! dispatcher; none of these inputs may panic or abort the host.

use risky_core::{Cpu64, GuestMemory, MemFault, Perm};
use risky_memory::ContigArena;
use risky_syscall::vfs::{AT_EMPTY_PATH, AT_FDCWD, AT_REMOVEDIR, mode};
use risky_syscall::vfs_v2::HostDirFs;
use risky_syscall::{
    EFAULT, EINVAL, EISDIR, ENOENT, ENOMEM, LinuxLike, SyscallContext, SyscallHandler,
    SyscallOutcome, nr,
};

fn call(h: &mut LinuxLike, mem: &mut dyn GuestMemory, nr: u64, args: [u64; 6]) -> i64 {
    let mut cpu = Cpu64::new();
    let out = h.dispatch(SyscallContext { cpu: &mut cpu, mem, nr, args });
    assert!(matches!(out, SyscallOutcome::Continue));
    cpu.x(10) as i64
}

fn quiet() -> LinuxLike {
    let mut h = LinuxLike::new();
    h.passthrough_io = false;
    h
}

fn put(mem: &mut dyn GuestMemory, addr: u64, bytes: &[u8]) {
    for (i, b) in bytes.iter().enumerate() {
        mem.write_u8(addr + i as u64, *b).unwrap();
    }
}

fn scratch(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("risky-hardening-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Guest memory whose only mapped page is the last one in the address
/// space, `[u64::MAX - 0xfff, u64::MAX]`, readable and writable. Any
/// address arithmetic that runs past it must wrap, not panic.
struct TopPage([u8; 0x1000]);

const TOP: u64 = u64::MAX - 0xfff;

impl TopPage {
    fn new() -> Self {
        Self([b'a'; 0x1000])
    }
    fn off(addr: u64, len: u64) -> Result<usize, MemFault> {
        if addr < TOP || addr.checked_add(len - 1).is_none() {
            return Err(MemFault::PermissionDenied { addr, want: Perm::R, have: Perm::NONE });
        }
        Ok((addr - TOP) as usize)
    }
}

impl GuestMemory for TopPage {
    fn read_u8(&self, a: u64) -> Result<u8, MemFault> {
        Ok(self.0[Self::off(a, 1)?])
    }
    fn read_u16(&self, a: u64) -> Result<u16, MemFault> {
        let o = Self::off(a, 2)?;
        Ok(u16::from_le_bytes(self.0[o..o + 2].try_into().unwrap()))
    }
    fn read_u32(&self, a: u64) -> Result<u32, MemFault> {
        let o = Self::off(a, 4)?;
        Ok(u32::from_le_bytes(self.0[o..o + 4].try_into().unwrap()))
    }
    fn read_u64(&self, a: u64) -> Result<u64, MemFault> {
        let o = Self::off(a, 8)?;
        Ok(u64::from_le_bytes(self.0[o..o + 8].try_into().unwrap()))
    }
    fn write_u8(&mut self, a: u64, v: u8) -> Result<(), MemFault> {
        self.0[Self::off(a, 1)?] = v;
        Ok(())
    }
    fn write_u16(&mut self, a: u64, v: u16) -> Result<(), MemFault> {
        let o = Self::off(a, 2)?;
        self.0[o..o + 2].copy_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn write_u32(&mut self, a: u64, v: u32) -> Result<(), MemFault> {
        let o = Self::off(a, 4)?;
        self.0[o..o + 4].copy_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn write_u64(&mut self, a: u64, v: u64) -> Result<(), MemFault> {
        let o = Self::off(a, 8)?;
        self.0[o..o + 8].copy_from_slice(&v.to_le_bytes());
        Ok(())
    }
    fn fetch_u16(&self, a: u64) -> Result<u16, MemFault> {
        self.read_u16(a)
    }
    fn fetch_u32(&self, a: u64) -> Result<u32, MemFault> {
        self.read_u32(a)
    }
}

#[test]
fn stdout_write_with_huge_length_copies_up_to_the_fault() {
    let mut h = quiet();
    let mut mem = ContigArena::new(0x1000, 0x2000);
    mem.map(0x1000, 0x2000, Perm::RW).unwrap();
    put(&mut mem, 0x2ffc, b"tail");
    // Previously `Vec::with_capacity(u64::MAX)` panicked (or aborted).
    let n = call(&mut h, &mut mem, nr::WRITE, [1, 0x2ffc, u64::MAX, 0, 0, 0]);
    assert_eq!(n, 4, "write returns the bytes copied before the fault");
    assert_eq!(h.captured_stdout, b"tail");
    // Nothing readable at all: -EFAULT, nothing captured.
    let n = call(&mut h, &mut mem, nr::WRITE, [2, 0x9000, u64::MAX, 0, 0, 0]);
    assert_eq!(n, -EFAULT);
    assert!(h.captured_stderr.is_empty());
}

#[test]
fn stdout_write_larger_than_one_chunk_is_complete() {
    let mut h = quiet();
    let mut mem = ContigArena::new(0x1_0000, 0x3_0000);
    mem.map(0x1_0000, 0x3_0000, Perm::RW).unwrap();
    let data: Vec<u8> = (0..0x2_1000u32).map(|i| i as u8).collect();
    put(&mut mem, 0x1_0000, &data);
    let n = call(&mut h, &mut mem, nr::WRITE, [1, 0x1_0000, data.len() as u64, 0, 0, 0]);
    assert_eq!(n, data.len() as i64);
    assert_eq!(h.captured_stdout, data);
}

#[test]
fn writev_bounds_iovec_count_lengths_and_addresses() {
    let mut h = quiet();
    let mut mem = ContigArena::new(0x1000, 0x2000);
    mem.map(0x1000, 0x2000, Perm::RW).unwrap();
    put(&mut mem, 0x2000, b"hi");
    put(&mut mem, 0x2ffd, b"end");
    // iov[0] = {0x2000, 2}, iov[1] = {0x2ffd, huge}
    mem.write_u64(0x1000, 0x2000).unwrap();
    mem.write_u64(0x1008, 2).unwrap();
    mem.write_u64(0x1010, 0x2ffd).unwrap();
    mem.write_u64(0x1018, 1 << 40).unwrap();
    let n = call(&mut h, &mut mem, nr::WRITEV, [1, 0x1000, 2, 0, 0, 0]);
    assert_eq!(n, 5);
    assert_eq!(h.captured_stdout, b"hiend");

    assert_eq!(call(&mut h, &mut mem, nr::WRITEV, [1, 0x1000, 1025, 0, 0, 0]), -EINVAL);
    assert_eq!(call(&mut h, &mut mem, nr::WRITEV, [1, u64::MAX - 7, 1, 0, 0, 0]), -EFAULT);
    // A length above SSIZE_MAX is rejected before anything is written.
    mem.write_u64(0x1008, u64::MAX).unwrap();
    assert_eq!(call(&mut h, &mut mem, nr::WRITEV, [1, 0x1000, 1, 0, 0, 0]), -EINVAL);
    assert_eq!(h.captured_stdout, b"hiend");
}

#[test]
fn mmap_and_munmap_reject_overflowing_lengths() {
    let mut mem = ContigArena::new(0x1000, 0x1000);
    // Unconfigured handler (mmap_top = mmap_floor = 0): used to underflow.
    let mut h = quiet();
    assert_eq!(call(&mut h, &mut mem, nr::MMAP, [0, 4096, 3, 0x22, u64::MAX, 0]), -ENOMEM);
    assert!(h.host_alloc(&mut mem, 1).is_err());

    let mut h = quiet();
    h.configure(0x10_0000, 0x20_0000, 0x30_0000, 0x40_0000);
    // mmap zeroes what it returns and munmap changes permissions, so the
    // region must exist.
    let mut mem = ContigArena::new(0x30_0000, 0x10_0000);
    mem.map(0x30_0000, 0x10_0000, Perm::RW).unwrap();
    // Rounding u64::MAX up to a page used to overflow.
    assert_eq!(call(&mut h, &mut mem, nr::MMAP, [0, u64::MAX, 3, 0x22, u64::MAX, 0]), -ENOMEM);
    assert_eq!(call(&mut h, &mut mem, nr::MUNMAP, [0x40_0000, u64::MAX, 0, 0, 0, 0]), -EINVAL);
    assert_eq!(h.mmap_top, 0x40_0000);

    let a = call(&mut h, &mut mem, nr::MMAP, [0, 0x1000, 3, 0x22, u64::MAX, 0]);
    assert_eq!(a, 0x3f_f000);
    // An oversized LIFO munmap cannot raise mmap_top above the region.
    assert_eq!(call(&mut h, &mut mem, nr::MUNMAP, [a as u64, 1 << 40, 0, 0, 0, 0]), 0);
    assert_eq!(h.mmap_top, 0x40_0000);
}

#[test]
fn buffers_at_the_top_of_the_address_space_do_not_wrap() {
    let mut h = quiet();
    let mut mem = TopPage::new();
    // write(1, u64::MAX - 3, 16): four readable bytes, then the end.
    assert_eq!(call(&mut h, &mut mem, nr::WRITE, [1, u64::MAX - 3, 16, 0, 0, 0]), 4);
    assert_eq!(h.captured_stdout, b"aaaa");
    // getrandom fills the bytes that exist and reports how many.
    assert_eq!(call(&mut h, &mut mem, nr::GETRANDOM, [u64::MAX - 1, 16, 0, 0, 0, 0]), 2);
    // Fixed-size output structs that would wrap fault instead.
    assert_eq!(call(&mut h, &mut mem, nr::UNAME, [u64::MAX - 10, 0, 0, 0, 0, 0]), -EFAULT);
    assert_eq!(call(&mut h, &mut mem, nr::FSTAT, [1, u64::MAX - 100, 0, 0, 0, 0]), -EFAULT);
    assert_eq!(call(&mut h, &mut mem, nr::GETCWD, [u64::MAX, 2, 0, 0, 0, 0]), -EFAULT);
    assert_eq!(call(&mut h, &mut mem, nr::CLOCK_GETTIME, [0, u64::MAX - 7, 0, 0, 0, 0]), 0);
    assert_eq!(call(&mut h, &mut mem, nr::GETTIMEOFDAY, [u64::MAX - 7, 0, 0, 0, 0, 0]), 0);
    assert_eq!(call(&mut h, &mut mem, nr::PRLIMIT64, [0, 0, 0, u64::MAX - 7, 0, 0]), 0);
    // An unterminated path running off the top is a fault, not a panic.
    assert_eq!(call(&mut h, &mut mem, nr::OPENAT, [AT_FDCWD as u64, u64::MAX - 3, 0, 0, 0, 0]), -EFAULT);
    assert_eq!(
        call(&mut h, &mut mem, nr::NEWFSTATAT, [AT_FDCWD as u64, u64::MAX - 3, TOP, 0, 0, 0]),
        -EFAULT
    );
}

#[test]
fn getdents64_returns_every_entry_across_small_buffers() {
    let root = scratch("dents");
    let mut want: Vec<String> = (0..50).map(|i| format!("file-{i:03}")).collect();
    for name in &want {
        std::fs::write(root.join(name), "").unwrap();
    }
    let mut h = quiet().with_vfs(HostDirFs::new(&root).unwrap());
    let mut mem = ContigArena::new(0x1000, 0x8000);
    mem.map(0x1000, 0x8000, Perm::RW).unwrap();
    put(&mut mem, 0x1000, b"/\0");
    let fd = call(&mut h, &mut mem, nr::OPENAT, [AT_FDCWD as u64, 0x1000, 0, 0, 0, 0]) as u64;

    // Smaller than one 32-byte record: -EINVAL, and nothing is lost.
    assert_eq!(call(&mut h, &mut mem, nr::GETDENTS64, [fd, 0x2000, 16, 0, 0, 0]), -EINVAL);
    // An unwritable buffer: -EFAULT, and nothing is lost.
    assert_eq!(call(&mut h, &mut mem, nr::GETDENTS64, [fd, 0x9_0000, 256, 0, 0, 0]), -EFAULT);

    let mut got = Vec::new();
    let mut last_off = 0;
    loop {
        let n = call(&mut h, &mut mem, nr::GETDENTS64, [fd, 0x2000, 100, 0, 0, 0]);
        assert!(n >= 0, "getdents64 failed: {n}");
        if n == 0 {
            break;
        }
        let mut p = 0x2000u64;
        while p < 0x2000 + n as u64 {
            let off = mem.read_u64(p + 8).unwrap();
            assert!(off > last_off, "d_off must increase");
            last_off = off;
            let reclen = u64::from(mem.read_u16(p + 16).unwrap());
            let mut name = Vec::new();
            let mut q = p + 19;
            while let Ok(b) = mem.read_u8(q) {
                if b == 0 {
                    break;
                }
                name.push(b);
                q += 1;
            }
            got.push(String::from_utf8(name).unwrap());
            p += reclen;
        }
    }
    want.extend([".".to_string(), "..".to_string()]);
    got.sort();
    want.sort();
    assert_eq!(got, want, "entries were dropped between getdents64 calls");
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn newfstatat_with_at_empty_path_stats_the_descriptor() {
    let mut h = quiet();
    let mut mem = ContigArena::new(0x1000, 0x2000);
    mem.map(0x1000, 0x2000, Perm::RW).unwrap();
    put(&mut mem, 0x1000, b"\0");
    let rc = call(&mut h, &mut mem, nr::NEWFSTATAT, [1, 0x1000, 0x2000, AT_EMPTY_PATH as u64, 0, 0]);
    assert_eq!(rc, 0);
    assert_eq!(mem.read_u32(0x2000 + 16).unwrap() & 0o170000, mode::S_IFCHR);
    // An empty path without AT_EMPTY_PATH is ENOENT, as on Linux.
    let rc = call(&mut h, &mut mem, nr::NEWFSTATAT, [1, 0x1000, 0x2000, 0, 0, 0]);
    assert_eq!(rc, -ENOENT);
}

#[test]
fn unlinkat_passes_at_removedir_through_dispatch() {
    let root = scratch("rmdir");
    std::fs::create_dir_all(root.join("d")).unwrap();
    let mut h = quiet().with_vfs(HostDirFs::new(&root).unwrap().writable(true));
    let mut mem = ContigArena::new(0x1000, 0x1000);
    mem.map(0x1000, 0x1000, Perm::RW).unwrap();
    put(&mut mem, 0x1000, b"/d\0");
    let path = [AT_FDCWD as u64, 0x1000];
    assert_eq!(call(&mut h, &mut mem, nr::UNLINKAT, [path[0], path[1], 0, 0, 0, 0]), -EISDIR);
    assert!(root.join("d").exists());
    let rc = call(&mut h, &mut mem, nr::UNLINKAT, [path[0], path[1], AT_REMOVEDIR as u64, 0, 0, 0]);
    assert_eq!(rc, 0);
    assert!(!root.join("d").exists());
    std::fs::remove_dir_all(&root).ok();
}

const MIB: u64 = 1 << 20;
const IO_MEM: u64 = 0x10_0000;
const IO_PATH: u64 = IO_MEM;
const IO_IOV: u64 = IO_MEM + 0x1000;
const IO_BUF1: u64 = IO_MEM + 0x10_0000; // 2 MiB
const IO_BUF2: u64 = IO_MEM + 0x40_0000; // 16 bytes

/// Guest memory with the path `/f` and a two-entry iovec array: a 2 MiB
/// buffer, then a 16-byte one, both filled with 0xee.
fn vectored_io_memory() -> ContigArena {
    let mut mem = ContigArena::new(IO_MEM, 0x80_0000);
    mem.map(IO_MEM, 0x80_0000, Perm::RW).unwrap();
    put(&mut mem, IO_PATH, b"/f\0");
    for (k, (base, len)) in [(IO_BUF1, 2 * MIB), (IO_BUF2, 16)].into_iter().enumerate() {
        mem.write_u64(IO_IOV + 16 * k as u64, base).unwrap();
        mem.write_u64(IO_IOV + 16 * k as u64 + 8, len).unwrap();
    }
    mem.write_bytes_unchecked(IO_BUF1, &vec![0xee; 2 * MIB as usize]).unwrap();
    mem.write_bytes_unchecked(IO_BUF2, &[0xee; 16]).unwrap();
    mem
}

/// A file transfer covers at most 1 MiB per buffer. `writev` must not go on
/// to the next buffer after writing only part of one: the count would then
/// describe bytes other than those written.
#[test]
fn writev_stops_at_a_partly_written_buffer() {
    let root = scratch("writev-partial");
    let mut h = quiet().with_vfs(HostDirFs::new(&root).unwrap().writable(true));
    let mut mem = vectored_io_memory();
    mem.write_bytes_unchecked(IO_BUF2, b"SECOND-BUFFER!!!").unwrap();
    let fd = call(&mut h, &mut mem, nr::OPENAT, [AT_FDCWD as u64, IO_PATH, 0x41, 0o644, 0, 0]); // O_WRONLY | O_CREAT
    assert!(fd >= 3, "{fd}");
    let n = call(&mut h, &mut mem, nr::WRITEV, [fd as u64, IO_IOV, 2, 0, 0, 0]);
    assert_eq!(n, MIB as i64);
    let file = std::fs::read(root.join("f")).unwrap();
    assert_eq!(file.len() as u64, MIB);
    assert!(file.iter().all(|&b| b == 0xee), "only the first buffer's first MiB was written");
    std::fs::remove_dir_all(&root).ok();
}

/// The same for `readv`: after filling 1 MiB of the first buffer it stops,
/// leaving the rest of it and the second buffer untouched.
#[test]
fn readv_stops_at_a_partly_filled_buffer() {
    let root = scratch("readv-partial");
    let data: Vec<u8> = (0..3 * MIB).map(|i| (i % 251) as u8).collect();
    std::fs::write(root.join("f"), &data).unwrap();
    let mut h = quiet().with_vfs(HostDirFs::new(&root).unwrap());
    let mut mem = vectored_io_memory();
    let fd = call(&mut h, &mut mem, nr::OPENAT, [AT_FDCWD as u64, IO_PATH, 0, 0, 0, 0]);
    assert!(fd >= 3, "{fd}");
    let n = call(&mut h, &mut mem, nr::READV, [fd as u64, IO_IOV, 2, 0, 0, 0]);
    assert_eq!(n, MIB as i64);
    let buf1 = mem.read_bytes_unchecked(IO_BUF1, 2 * MIB as usize).unwrap();
    assert_eq!(&buf1[..MIB as usize], &data[..MIB as usize]);
    assert!(buf1[MIB as usize..].iter().all(|&b| b == 0xee), "the rest of the first buffer is untouched");
    assert_eq!(mem.read_bytes_unchecked(IO_BUF2, 16).unwrap(), &[0xee; 16], "the second buffer is untouched");
    std::fs::remove_dir_all(&root).ok();
}

/// After the end of a directory, `getdents64` keeps returning 0 until the
/// descriptor is rewound, as on Linux; it does not start over with `.` and
/// `..`.
#[test]
fn getdents64_stays_at_the_end_until_rewound() {
    let root = scratch("getdents-eof");
    std::fs::create_dir_all(root.join("d")).unwrap();
    std::fs::write(root.join("d/x"), b"").unwrap();
    let mut h = quiet().with_vfs(HostDirFs::new(&root).unwrap());
    let mut mem = ContigArena::new(0x1000, 0x2000);
    mem.map(0x1000, 0x2000, Perm::RW).unwrap();
    put(&mut mem, 0x1000, b"/d\0");
    let fd = call(&mut h, &mut mem, nr::OPENAT, [AT_FDCWD as u64, 0x1000, 0x1_0000, 0, 0, 0]); // O_DIRECTORY
    assert!(fd >= 3, "{fd}");
    let first = call(&mut h, &mut mem, nr::GETDENTS64, [fd as u64, 0x2000, 0x1000, 0, 0, 0]);
    assert!(first > 0, "`.`, `..`, and `x`");
    for _ in 0..2 {
        assert_eq!(call(&mut h, &mut mem, nr::GETDENTS64, [fd as u64, 0x2000, 0x1000, 0, 0, 0]), 0);
    }
    assert_eq!(call(&mut h, &mut mem, nr::LSEEK, [fd as u64, 0, 0, 0, 0, 0]), 0);
    assert_eq!(call(&mut h, &mut mem, nr::GETDENTS64, [fd as u64, 0x2000, 0x1000, 0, 0, 0]), first, "a rewind lists the directory again");
    std::fs::remove_dir_all(&root).ok();
}
